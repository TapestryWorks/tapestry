use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};
use tracing::{debug, warn};

use tapestry_protocol::{
    Command, ErrorEvent, EventMsg, SessionConfiguredEvent, Submission, SubmissionId, ThreadId,
    ThreadSettings, TurnAbortReason, TurnAbortedEvent, TurnId,
};

use crate::agent::AgentLoop;
use crate::clock::{Clock, SystemClock};
use crate::config::ThreadConfig;
use crate::engine::AgentEngine;
use crate::error::CoreError;
use crate::model::Llm;
use crate::projection::ConversationProjection;
use crate::recorder::Recorder;
use crate::session;
use crate::skills::Skills;
use crate::store::port::{EventStore, EventSubscription, SessionLease};
use crate::store::{InMemoryEventStore, NamespacedEventStore};
use crate::telemetry::TraceReporter;
use crate::tool::ToolRegistry;

/// Routing identity shared by an agent and the agents it invokes in one turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TurnIdentity {
    pub session_id: ThreadId,
    pub task_id: TurnId,
}

tokio::task_local! { static ACTIVE_TURN: TurnIdentity; }

impl TurnIdentity {
    /// Capture before spawning independent work or serializing a downstream request.
    pub fn current() -> Option<Self> {
        ACTIVE_TURN.try_with(|identity| *identity).ok()
    }

    /// Explicitly propagate the identity into independently spawned work.
    pub async fn scope<F: std::future::Future>(self, future: F) -> F::Output {
        ACTIVE_TURN.scope(self, future).await
    }

    /// Run a child agent in an explicitly named namespace with the parent's identifiers.
    pub async fn start_child(
        self,
        builder: ThreadBuilder,
        settings: tapestry_protocol::ThreadSettings,
        content: String,
        name: Option<String>,
    ) -> Result<(TapestryThread, ThreadHandle, SubmissionId), CoreError> {
        if builder.namespace.is_none() {
            return Err(CoreError::InvalidInput(
                "child agent requires an explicit agent namespace".into(),
            ));
        }
        builder
            .start_session(
                Some(self.session_id),
                Some(self.task_id),
                settings,
                content,
                name,
            )
            .await
    }
}

const DEFAULT_CHANNEL_CAPACITY: usize = 64;

/// Per-thread session state owned by the worker task. History is not kept
/// here: it is the projection of the event log, owned by the [`Recorder`].
#[derive(Default)]
struct Session {
    /// Accumulated `UpdateSettings`, applied on top of built-in defaults.
    /// Used directly by the legacy [`Backend::Loop`] path.
    config: ThreadConfig,
    /// Same accumulation, kept as raw `ThreadSettings` for [`Backend::Engine`],
    /// which re-resolves the effective config (including engine defaults and
    /// the selected profile) every turn.
    settings: ThreadSettings,
    configured: bool,
    active_turn: Option<TurnId>,
}

/// Merge `update` onto `base`: only fields set in `update` change, matching
/// [`ThreadConfig::apply_settings`]'s "last write wins per field" semantics
/// but kept as raw, optional `ThreadSettings` (no built-in defaults applied).
fn merge_settings(base: &mut ThreadSettings, update: &ThreadSettings) {
    macro_rules! merge_field {
        ($field:ident) => {
            if update.$field.is_some() {
                base.$field = update.$field.clone();
            }
        };
    }
    merge_field!(model);
    merge_field!(system_prompt);
    merge_field!(max_tool_iterations);
    merge_field!(agent_name);
    merge_field!(include_time_context);
    merge_field!(memory_compression);
    merge_field!(personal_memory);
}

fn validate_user_name(name: &str) -> Result<(), CoreError> {
    if name.trim().is_empty() {
        return Err(CoreError::InvalidInput("name must not be empty".into()));
    }
    if name.contains(['\n', '\r']) {
        return Err(CoreError::InvalidInput(
            "name must not contain line breaks".into(),
        ));
    }
    Ok(())
}

/// Handle for submitting commands to a thread and subscribing to its events.
#[derive(Clone)]
pub struct ThreadHandle {
    thread_id: ThreadId,
    submission_tx: mpsc::Sender<Submission>,
    store: Arc<dyn EventStore>,
}

impl ThreadHandle {
    pub fn thread_id(&self) -> ThreadId {
        self.thread_id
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

    /// Follow the thread's event log from just after `after_log_position` (0 = from the
    /// start). Every subscription has its own cursor and sees every event.
    pub async fn subscribe(&self, after_log_position: u64) -> Result<EventSubscription, CoreError> {
        self.store
            .subscribe(self.thread_id, after_log_position)
            .await
    }
}

/// Configures and starts a [`TapestryThread`].
pub struct ThreadBuilder {
    model: Option<Arc<dyn Llm>>,
    tools: Option<Arc<ToolRegistry>>,
    clock: Arc<dyn Clock>,
    store: Arc<dyn EventStore>,
    agent_loop: Option<AgentLoop>,
    trace_reporter: Option<TraceReporter>,
    history_recall: bool,
    namespace: Option<String>,
    skills: Option<Arc<Skills>>,
    /// Set by [`AgentEngine::thread_builder`]: routes this thread through the
    /// shared resource pool instead of a fixed [`AgentLoop`]. Mutually
    /// exclusive with `model`/`tools`/`agent_loop`/`skills`/`history_recall`/
    /// `trace_reporter`, which the engine supplies instead.
    engine: Option<Arc<AgentEngine>>,
    engine_profile: Option<String>,
}

impl ThreadBuilder {
    /// Build a thread that resolves its configuration and resources from
    /// `engine` every turn, optionally scoped to one named profile. Used by
    /// [`AgentEngine::thread_builder`], which has already validated the
    /// profile exists.
    pub(crate) fn from_engine(engine: Arc<AgentEngine>, profile: Option<String>) -> Self {
        ThreadBuilder {
            model: None,
            tools: None,
            clock: Arc::new(SystemClock),
            store: Arc::new(InMemoryEventStore::new()),
            agent_loop: None,
            trace_reporter: None,
            history_recall: false,
            namespace: None,
            skills: None,
            engine: Some(engine),
            engine_profile: profile,
        }
    }

    /// Restore a session before submitting a turn. Share the event store across calls.
    pub async fn start_session(
        self,
        session_id: Option<ThreadId>,
        task_id: Option<TurnId>,
        settings: tapestry_protocol::ThreadSettings,
        content: String,
        name: Option<String>,
    ) -> Result<(TapestryThread, ThreadHandle, SubmissionId), CoreError> {
        let (thread, handle, _) = self.prepare_session(session_id, task_id).await?;
        handle.submit(Command::UpdateSettings { settings }).await?;
        let submission = handle
            .submit(Command::StartTurn {
                content,
                name,
                turn_id: task_id,
            })
            .await?;
        Ok((thread, handle, submission))
    }

    /// Prepare one managed session under an execution lease, before submitting
    /// commands. Returns the last persisted position for a live-only subscription.
    pub async fn prepare_session(
        mut self,
        session_id: Option<ThreadId>,
        task_id: Option<TurnId>,
    ) -> Result<(TapestryThread, ThreadHandle, u64), CoreError> {
        self.apply_namespace();
        let prepared = session::prepare(self.store.as_ref(), session_id, task_id).await?;
        let cursor = prepared.history.cursor;
        let (thread, handle) = self.start(
            prepared.id,
            prepared.history.projection,
            Some(prepared.lease),
        );
        Ok((thread, handle, cursor))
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

    /// Where the thread's events are stored; defaults to [`InMemoryEventStore`].
    pub fn event_store(mut self, store: Arc<dyn EventStore>) -> Self {
        self.store = store;
        self
    }

    /// Enable the built-in `recall_history` tool for this thread.
    pub fn with_history_recall(mut self) -> Self {
        self.history_recall = true;
        self
    }

    /// Share `skills` with the agent loop: registers its `load_skill` tool
    /// (if non-empty) and makes its catalog visible to `reasoning`. Applies to
    /// a custom `agent_loop` too, if one is supplied.
    pub fn with_skills(mut self, skills: Skills) -> Self {
        self.skills = Some(Arc::new(skills));
        self
    }

    pub fn agent_loop(mut self, agent_loop: AgentLoop) -> Self {
        self.agent_loop = Some(agent_loop);
        self
    }

    /// Enable tracing for this thread, including a custom agent loop if supplied.
    pub fn trace_reporter(mut self, reporter: TraceReporter) -> Self {
        self.trace_reporter = Some(reporter);
        self
    }

    /// Start a new thread. Must be called within a Tokio runtime.
    pub fn spawn(mut self) -> (TapestryThread, ThreadHandle) {
        self.apply_namespace();
        self.start(ThreadId::new(), ConversationProjection::new(), None)
    }

    /// Continue an existing thread from its event log: history is folded from
    /// the log and new events continue their log positions. Settings are not
    /// stored in the log, so the resumed thread is unconfigured until
    /// `UpdateSettings`. This low-level API requires caller-side exclusivity;
    /// use `prepare_session` or `start_session` for managed execution.
    pub async fn resume(
        mut self,
        thread_id: ThreadId,
    ) -> Result<(TapestryThread, ThreadHandle), CoreError> {
        self.apply_namespace();
        let history = session::replay(self.store.as_ref(), thread_id).await?;
        Ok(self.start(thread_id, history.projection, None))
    }

    fn start(
        self,
        thread_id: ThreadId,
        projection: ConversationProjection,
        lease: Option<SessionLease>,
    ) -> (TapestryThread, ThreadHandle) {
        let (submission_tx, submission_rx) = mpsc::channel(DEFAULT_CHANNEL_CAPACITY);
        let handle = ThreadHandle {
            thread_id,
            submission_tx,
            store: self.store.clone(),
        };
        let mut recorder =
            Recorder::with_projection(self.store, self.clock.clone(), thread_id, projection);
        recorder.set_lease(lease);
        let backend = if let Some(engine) = self.engine {
            Backend::Engine {
                engine,
                profile: self.engine_profile,
                clock: self.clock,
            }
        } else {
            let agent_loop = match self.agent_loop {
                Some(agent_loop) => agent_loop,
                None => AgentLoop::with_clock(
                    self.model.expect("legacy thread builder always sets model"),
                    self.tools.expect("legacy thread builder always sets tools"),
                    self.clock,
                ),
            };
            let agent_loop = if self.history_recall {
                agent_loop.with_history_recall()
            } else {
                agent_loop
            };
            let agent_loop = match self.trace_reporter {
                Some(reporter) => agent_loop.with_trace_reporter(reporter),
                None => agent_loop,
            };
            let agent_loop = match self.skills {
                Some(skills) => agent_loop.with_skills(skills),
                None => agent_loop,
            };
            Backend::Loop(agent_loop)
        };
        let worker = tokio::spawn(run_thread_loop(submission_rx, recorder, backend));

        let thread = TapestryThread {
            thread_id,
            handle: handle.clone(),
            worker,
        };
        (thread, handle)
    }
}

/// A long-lived agent thread: a submission queue in, an event log out.
pub struct TapestryThread {
    thread_id: ThreadId,
    handle: ThreadHandle,
    worker: JoinHandle<()>,
}

impl TapestryThread {
    pub fn builder(model: Arc<dyn Llm>, tools: Arc<ToolRegistry>) -> ThreadBuilder {
        ThreadBuilder {
            model: Some(model),
            tools: Some(tools),
            clock: Arc::new(SystemClock),
            store: Arc::new(InMemoryEventStore::new()),
            agent_loop: None,
            trace_reporter: None,
            history_recall: false,
            namespace: None,
            skills: None,
            engine: None,
            engine_profile: None,
        }
    }

    pub fn spawn(model: Arc<dyn Llm>, tools: Arc<ToolRegistry>) -> (Self, ThreadHandle) {
        Self::builder(model, tools).spawn()
    }

    pub fn spawn_with_clock(
        model: Arc<dyn Llm>,
        tools: Arc<ToolRegistry>,
        clock: Arc<dyn Clock>,
    ) -> (Self, ThreadHandle) {
        Self::builder(model, tools).clock(clock).spawn()
    }

    pub fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    /// Obtain a handle that can abort the worker, including an in-flight submission.
    pub fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.worker.abort_handle()
    }

    /// Wait for queued submissions to finish after closing the submission channel.
    /// Drop all external `ThreadHandle` clones before calling.
    pub async fn join(self) -> Result<(), JoinError> {
        drop(self.handle);
        self.worker.await
    }

    pub fn handle(&self) -> ThreadHandle {
        self.handle.clone()
    }
}

/// Which turn-driving mechanism a thread uses: the legacy fixed
/// [`AgentLoop`], or a shared [`AgentEngine`] resolved fresh every turn.
enum Backend {
    Loop(AgentLoop),
    Engine {
        engine: Arc<AgentEngine>,
        profile: Option<String>,
        clock: Arc<dyn Clock>,
    },
}

async fn run_thread_loop(
    mut submission_rx: mpsc::Receiver<Submission>,
    mut recorder: Recorder,
    backend: Backend,
) {
    let mut session = Session::default();

    while let Some(submission) = submission_rx.recv().await {
        debug!(submission_id = %submission.id, "processing submission");
        recorder.begin_submission(submission.id);

        let result =
            process_submission(&backend, &mut session, &mut recorder, submission.command).await;

        match result {
            Ok(()) => {}
            // Record an error with the turn id of the failed submission when
            // the store still accepts writes; otherwise keep the append error.
            Err(err) => {
                let message = err.to_string();
                if let Err(err) = recorder
                    .record(EventMsg::Error(ErrorEvent { message }))
                    .await
                {
                    warn!(?err, submission_id = %submission.id, "failed to record error");
                }
            }
        }
    }
}

async fn process_submission(
    backend: &Backend,
    session: &mut Session,
    recorder: &mut Recorder,
    command: Command,
) -> Result<(), CoreError> {
    match command {
        Command::UpdateSettings { settings } => {
            if settings
                .memory_compression
                .is_some_and(|policy| !policy.is_valid())
            {
                return Err(CoreError::InvalidInput(
                    "memory compression requires 0 < target_bytes < trigger_bytes".into(),
                ));
            }
            match backend {
                Backend::Loop(_) => {
                    if session.configured {
                        session.config.apply_settings(&settings);
                    } else {
                        let mut config = session.config.clone();
                        config.apply_settings(&settings);
                        let thread_id = recorder.thread_id();
                        recorder
                            .record(EventMsg::SessionConfigured(SessionConfiguredEvent {
                                thread_id,
                                model: config.model.clone(),
                            }))
                            .await?;
                        session.config = config;
                        session.configured = true;
                    }
                }
                Backend::Engine {
                    engine, profile, ..
                } => {
                    merge_settings(&mut session.settings, &settings);
                    if !session.configured {
                        let resources = engine.resolve(profile.as_deref(), &session.settings)?;
                        let thread_id = recorder.thread_id();
                        recorder
                            .record(EventMsg::SessionConfigured(SessionConfiguredEvent {
                                thread_id,
                                model: resources.config.model.clone(),
                            }))
                            .await?;
                        session.configured = true;
                    }
                }
            }
        }
        Command::Interrupt => {
            recorder.set_turn(session.active_turn.take());
            recorder
                .record(EventMsg::TurnAborted(TurnAbortedEvent {
                    reason: TurnAbortReason::Interrupted,
                    message: Some("interrupted by client".into()),
                }))
                .await?;
        }
        Command::StartTurn {
            content,
            name,
            turn_id,
        } => {
            if !session.configured {
                return Err(CoreError::NotConfigured);
            }
            if session.active_turn.is_some() {
                return Err(CoreError::TurnInProgress);
            }
            if let Some(name) = &name {
                validate_user_name(name)?;
            }

            if let Some(id) = turn_id.filter(|_| recorder.managed()) {
                session::ensure_task_is_new(&recorder.events().await?, id)?;
            }
            let turn_id = turn_id.unwrap_or_else(TurnId::new);
            session.active_turn = Some(turn_id);
            let identity = TurnIdentity {
                session_id: recorder.thread_id(),
                task_id: turn_id,
            };
            let run_result = match backend {
                Backend::Loop(agent_loop) => {
                    ACTIVE_TURN
                        .scope(
                            identity,
                            agent_loop.forward(recorder, turn_id, content, name, &session.config),
                        )
                        .await
                }
                Backend::Engine {
                    engine,
                    profile,
                    clock,
                } => {
                    ACTIVE_TURN
                        .scope(
                            identity,
                            engine.forward(
                                recorder,
                                turn_id,
                                content,
                                name,
                                profile.as_deref(),
                                &session.settings,
                                clock.as_ref(),
                            ),
                        )
                        .await
                }
            };
            session.active_turn.take();
            run_result?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tapestry_protocol::{
        ConversationItem, Event, EventMsg, FinishReason, ModelRequest, ModelResponse,
        ThreadSettings,
    };

    use super::*;
    use crate::agent::{Agent, ReactAgent, StepOutput, TurnOutcome, TurnStep};
    use crate::clock::FixedClock;
    use crate::formatter::prompt::render_system_reminder;
    use crate::formatter::{Formatter, OpenAiFormatter};
    use crate::middleware::{HookCtx, Middleware, ToolDecision};
    use crate::model::MockLlm;
    use crate::skills::{Skill, Skills, LOAD_SKILL_TOOL_NAME};
    use crate::store::testing::FlakyStore;
    use crate::store::NewEvent;
    use crate::tool::{EchoTool, ToolRegistry};

    fn request_history(request: &ModelRequest) -> Vec<ConversationItem> {
        OpenAiFormatter.events_to_items(&request.events)
    }

    fn test_tools() -> Arc<ToolRegistry> {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        Arc::new(registry)
    }

    /// A thread handle plus one subscription that reads from the start.
    struct Client {
        handle: ThreadHandle,
        events: EventSubscription,
    }

    impl Client {
        async fn new(handle: ThreadHandle) -> Self {
            Self::after(handle, 0).await
        }

        async fn after(handle: ThreadHandle, log_position: u64) -> Self {
            let events = handle.subscribe(log_position).await.unwrap();
            Self { handle, events }
        }

        async fn spawn(model: Arc<dyn Llm>) -> Self {
            Self::new(TapestryThread::spawn(model, test_tools()).1).await
        }

        async fn send(&mut self, command: Command) -> Vec<Event> {
            let id = self.handle.submit(command).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), self.events.collect_events_for(id))
                .await
                .expect("no terminal event")
                .unwrap()
        }

        async fn settings(&self, settings: ThreadSettings) {
            self.handle
                .submit(Command::UpdateSettings { settings })
                .await
                .unwrap();
        }

        async fn configure(&mut self) -> Vec<Event> {
            self.send(Command::UpdateSettings {
                settings: ThreadSettings {
                    model: Some("mock-model".into()),
                    ..Default::default()
                },
            })
            .await
        }

        async fn configure_without_time_context(&mut self) {
            self.configure().await;
            self.settings(ThreadSettings {
                include_time_context: Some(false),
                ..Default::default()
            })
            .await;
        }

        async fn turn(&mut self, msg: &str, user_name: Option<&str>) -> Vec<Event> {
            self.send(Command::StartTurn {
                content: msg.into(),
                name: user_name.map(str::to_string),
                turn_id: None,
            })
            .await
        }
    }

    fn agent_text(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|e| match &e.msg {
                EventMsg::AssistantMessage(m) => m.content.clone(),
                _ => None,
            })
            .collect()
    }

    /// Echoes the number of history items it sees.
    struct HistoryCountModel;

    #[async_trait::async_trait]
    impl Llm for HistoryCountModel {
        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
            Ok(ModelResponse {
                content: Some(format!("items={}", request_history(&request).len())),
                tool_calls: vec![],
                usage: Default::default(),
            })
        }
    }

    /// Echoes the system prompt it receives.
    struct PromptEcho;

    #[async_trait::async_trait]
    impl Llm for PromptEcho {
        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
            Ok(ModelResponse {
                content: request.system_prompt,
                tool_calls: vec![],
                usage: Default::default(),
            })
        }
    }

    /// Behaves like [`MockLlm`] and records every request.
    #[derive(Default)]
    struct RecordingModel {
        requests: Mutex<Vec<ModelRequest>>,
    }

    #[async_trait::async_trait]
    impl Llm for RecordingModel {
        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
            self.requests.lock().unwrap().push(request.clone());
            MockLlm.complete(request).await
        }
    }

    struct FailingModel;

    #[async_trait::async_trait]
    impl Llm for FailingModel {
        async fn complete(&self, _: ModelRequest) -> Result<ModelResponse, CoreError> {
            Err(CoreError::Model("down".into()))
        }
    }

    struct ThreadMiddleware {
        tool_calls: Arc<AtomicUsize>,
        fail_before_model: bool,
        fail_after_step: bool,
    }

    #[async_trait::async_trait]
    impl Middleware for ThreadMiddleware {
        async fn before_model(
            &self,
            _ctx: &HookCtx<'_>,
            _events: &[tapestry_protocol::Event],
        ) -> Result<(), CoreError> {
            if self.fail_before_model {
                return Err(CoreError::Tool("middleware failure".into()));
            }
            Ok(())
        }

        async fn before_tool(
            &self,
            _ctx: &HookCtx<'_>,
            _call: &mut tapestry_protocol::ToolCall,
        ) -> Result<ToolDecision, CoreError> {
            self.tool_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolDecision::Continue)
        }

        async fn after_step(
            &self,
            _ctx: &HookCtx<'_>,
            _output: &StepOutput<'_>,
            _next_step: &mut TurnStep,
        ) -> Result<(), CoreError> {
            if self.fail_after_step {
                return Err(CoreError::Tool("middleware after_step failure".into()));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn thread_configure_and_turn() {
        let mut c = Client::spawn(Arc::new(MockLlm)).await;
        let config_events = c
            .send(Command::UpdateSettings {
                settings: ThreadSettings {
                    model: Some("mock-model".into()),
                    system_prompt: Some("test".into()),
                    ..Default::default()
                },
            })
            .await;
        match &config_events.last().unwrap().msg {
            EventMsg::SessionConfigured(e) => assert_eq!(e.thread_id, c.handle.thread_id()),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(config_events.last().unwrap().turn_id, None);

        let turn_events = c.turn("hello", None).await;
        assert!(turn_events
            .iter()
            .any(|e| matches!(e.msg, EventMsg::AssistantMessage(_))));
        assert!(matches!(
            turn_events.last().unwrap().msg,
            EventMsg::TurnComplete(_)
        ));
    }

    struct DemoSkill;

    impl Skill for DemoSkill {
        fn name(&self) -> &str {
            "demo"
        }
        fn description(&self) -> &str {
            "A demo skill"
        }
        fn content(&self) -> String {
            "Demo instructions".into()
        }
    }

    #[tokio::test]
    async fn thread_builder_wires_skill_catalog_and_load_skill_tool_into_requests() {
        let model = Arc::new(RecordingModel::default());
        let skills = Skills::new([Arc::new(DemoSkill) as Arc<dyn Skill>]).unwrap();
        let (_thread, handle) = TapestryThread::builder(model.clone(), test_tools())
            .with_skills(skills)
            .spawn();
        let mut c = Client::new(handle).await;
        c.configure().await;
        c.turn("hello", None).await;

        let requests = model.requests.lock().unwrap();
        let request = requests.last().unwrap();
        assert!(request
            .tools
            .iter()
            .any(|spec| spec.name == LOAD_SKILL_TOOL_NAME));
        assert!(request
            .system_prompt
            .as_deref()
            .is_some_and(|prompt| prompt.contains("demo")));
    }

    #[tokio::test]
    async fn thread_rejects_turn_before_configure() {
        let mut c = Client::spawn(Arc::new(MockLlm)).await;
        let events = c.turn("hello", None).await;
        let last = events.last().unwrap();
        assert!(matches!(last.msg, EventMsg::Error(_)));
        assert_eq!(last.turn_id, None);
    }

    #[tokio::test]
    async fn first_settings_emit_session_configured_and_later_ones_stay_silent() {
        let mut c = Client::spawn(Arc::new(PromptEcho)).await;
        let events = c
            .send(Command::UpdateSettings {
                settings: ThreadSettings {
                    model: Some("m1".into()),
                    system_prompt: Some("sys".into()),
                    ..Default::default()
                },
            })
            .await;
        match events.last().map(|e| &e.msg) {
            Some(EventMsg::SessionConfigured(e)) => assert_eq!(e.model, "m1"),
            other => panic!("unexpected {other:?}"),
        }

        c.settings(ThreadSettings {
            model: Some("m2".into()),
            ..Default::default()
        })
        .await;
        let events = c.turn("x", None).await;
        assert!(!events
            .iter()
            .any(|e| matches!(e.msg, EventMsg::SessionConfigured(_))));
        assert_eq!(agent_text(&events), "sys");
    }

    #[tokio::test]
    async fn first_settings_can_be_retried_after_the_confirmation_write_fails() {
        let store = Arc::new(FlakyStore::default());
        store.fail_once_after(0);
        let (_thread, handle) = TapestryThread::builder(Arc::new(PromptEcho), test_tools())
            .event_store(store)
            .spawn();
        let mut client = Client::new(handle).await;
        let first = client
            .send(Command::UpdateSettings {
                settings: ThreadSettings {
                    model: Some("uncommitted-model".into()),
                    system_prompt: Some("uncommitted prompt".into()),
                    ..Default::default()
                },
            })
            .await;
        assert!(
            matches!(&first[0].msg, EventMsg::Error(error) if error.message.contains("disk full"))
        );
        assert!(matches!(
            &client.turn("early", None).await[0].msg,
            EventMsg::Error(_)
        ));

        let retry = client
            .send(Command::UpdateSettings {
                settings: ThreadSettings::default(),
            })
            .await;
        assert!(matches!(
            &retry[0].msg,
            EventMsg::SessionConfigured(event) if event.model == ThreadConfig::default().model
        ));
        assert!(agent_text(&client.turn("after retry", None).await).is_empty());
    }

    #[tokio::test]
    async fn history_persists_across_turns() {
        let mut c = Client::spawn(Arc::new(HistoryCountModel)).await;
        c.configure_without_time_context().await;
        assert_eq!(agent_text(&c.turn("one", None).await), "items=1");
        // user, assistant, user
        assert_eq!(agent_text(&c.turn("two", None).await), "items=3");
    }

    struct RecallModel;

    #[async_trait::async_trait]
    impl Llm for RecallModel {
        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
            let tool_calls = if request.iteration == 0 {
                assert!(!request.events.iter().any(|event| {
                    matches!(&event.msg, EventMsg::UserMessage(message) if message.content.contains("NEEDLE"))
                }));
                let spec = request
                    .tools
                    .iter()
                    .find(|spec| spec.name == crate::RECALL_HISTORY_TOOL_NAME)
                    .expect("the recall tool must be advertised");
                vec![tapestry_protocol::ToolCall::new(
                    tapestry_protocol::ToolCallId::generate(),
                    &spec.name,
                    serde_json::json!({"query": "needle", "description": "look up earlier turns"}),
                )]
            } else {
                Vec::new()
            };
            Ok(ModelResponse {
                content: tool_calls.is_empty().then(|| "Recall complete".into()),
                tool_calls,
                usage: Default::default(),
            })
        }
    }

    #[tokio::test]
    async fn agent_recalls_history_from_its_resumed_thread_after_compaction() {
        use tapestry_protocol::{MemoryCompression, MemoryCompressionMode};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let store = Arc::new(crate::SqliteEventStore::open(&path).await.unwrap());
        let (thread, handle) = TapestryThread::builder(Arc::new(MockLlm), test_tools())
            .event_store(store.clone())
            .spawn();
        let thread_id = handle.thread_id();
        let mut client = Client::new(handle).await;
        client.configure_without_time_context().await;
        let prior_turn = client.turn("tool:echo NEEDLE", None).await;
        assert!(matches!(
            prior_turn.last().unwrap().msg,
            EventMsg::TurnComplete(_)
        ));
        let prior_turn_id = prior_turn[0].turn_id.unwrap();

        let warning = store
            .append(
                thread_id,
                NewEvent {
                    id: SubmissionId::new(),
                    turn_id: None,
                    timestamp_ms: 0,
                    msg: EventMsg::Warning(tapestry_protocol::WarningEvent {
                        message: "needle in a warning".into(),
                    }),
                },
            )
            .await
            .unwrap();
        store
            .append(
                ThreadId::new(),
                NewEvent {
                    id: SubmissionId::new(),
                    turn_id: Some(TurnId::new()),
                    timestamp_ms: 0,
                    msg: EventMsg::UserMessage(tapestry_protocol::UserMessageEvent {
                        name: None,
                        content: "needle in another thread".into(),
                    }),
                },
            )
            .await
            .unwrap();
        drop(client);
        thread.join().await.unwrap();
        drop(store);

        let store = Arc::new(crate::SqliteEventStore::open(&path).await.unwrap());
        let (_thread, handle) = TapestryThread::builder(Arc::new(RecallModel), test_tools())
            .event_store(store)
            .with_history_recall()
            .resume(thread_id)
            .await
            .unwrap();
        let mut client = Client::after(handle, warning.log_position).await;
        assert_eq!(
            client.configure().await[0].log_position,
            warning.log_position + 1
        );
        client
            .settings(ThreadSettings {
                memory_compression: Some(MemoryCompression {
                    mode: MemoryCompressionMode::Truncate,
                    trigger_bytes: 100,
                    target_bytes: 50,
                }),
                ..Default::default()
            })
            .await;
        let events = client.turn("needle in the current turn", None).await;
        assert!(events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::HistoryCompacted(_))));
        assert_eq!(agent_text(&events), "Recall complete");
        let result = events
            .iter()
            .find_map(|event| match &event.msg {
                EventMsg::ToolCallEnd(end) => Some(&end.result),
                _ => None,
            })
            .unwrap();
        assert_eq!(result.tool_name, crate::RECALL_HISTORY_TOOL_NAME);
        assert_eq!(result.status, tapestry_protocol::ToolCallStatus::Completed);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        let matches = output["matches"].as_array().unwrap();
        let roles: Vec<_> = matches
            .iter()
            .map(|entry| entry["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["assistant", "tool_result", "tool", "user"]);
        for entry in matches {
            assert_eq!(entry["turn_id"], serde_json::json!(prior_turn_id));
            assert!(entry["excerpt"].as_str().unwrap().contains("NEEDLE"));
        }
    }

    struct PersonalMemoryModel;

    #[async_trait::async_trait]
    impl Llm for PersonalMemoryModel {
        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
            use serde_json::{json, Value};
            use tapestry_protocol::{ToolCall, ToolCallId};

            if request
                .tools
                .iter()
                .any(|tool| tool.name == crate::EXTRACT_PERSONAL_MEMORY_TOOL_NAME)
            {
                assert_eq!(request.tools.len(), 1);
                assert_eq!(request.events.len(), 1);
                let EventMsg::UserMessage(message) = &request.events[0].msg else {
                    panic!("expected a user-only extraction request");
                };
                let input: Value = serde_json::from_str(&message.content).unwrap();
                let text = input["current_user_message"].as_str().unwrap();
                let previous = input["existing_personal_memory"].as_array().unwrap();
                let memories = match text {
                    "今后请用普通话回复" => json!([
                        {"key": "reply_language", "kind": "preference", "value": text},
                        {"key": "hobby", "kind": "interest", "value": "我喜欢帆船"}
                    ]),
                    "有空我长期关注 Rust" => json!([
                        {"key": "rust", "kind": "interest", "value": "长期关注 Rust"}
                    ]),
                    "改用粤语回复" => {
                        assert_eq!(previous[0]["key"], "rust");
                        assert_eq!(previous[1]["value"], "今后请用普通话回复");
                        json!([
                            {"key": "reply_language", "kind": "preference", "value": text}
                        ])
                    }
                    "提取服务故障" => return Err(CoreError::Model("unavailable".into())),
                    _ => json!([]),
                };
                return Ok(ModelResponse {
                    content: None,
                    tool_calls: vec![ToolCall::new(
                        ToolCallId::generate(),
                        crate::EXTRACT_PERSONAL_MEMORY_TOOL_NAME,
                        json!({"memories": memories}),
                    )],
                    usage: tapestry_protocol::TokenUsage {
                        input_tokens: 7,
                        ..Default::default()
                    },
                });
            }

            let history = request_history(&request);
            let memory = match history.first() {
                Some(ConversationItem::User { content, .. })
                    if content.starts_with("Personal memory from") =>
                {
                    content.clone()
                }
                _ => "no personal memory".into(),
            };
            Ok(ModelResponse {
                content: Some(memory),
                tool_calls: vec![],
                usage: Default::default(),
            })
        }
    }

    #[tokio::test]
    async fn personal_memory_is_automatically_extracted_and_corrected() {
        let mut client = Client::spawn(Arc::new(PersonalMemoryModel)).await;
        client.configure().await;
        let original = "今后请用普通话回复";
        assert_eq!(
            agent_text(&client.turn(original, Some("alice")).await),
            "no personal memory"
        );

        client
            .settings(ThreadSettings {
                personal_memory: Some(true),
                ..Default::default()
            })
            .await;
        let events = client.turn(original, Some("alice")).await;
        let first = events
            .iter()
            .find_map(|event| match &event.msg {
                EventMsg::PersonalMemoryUpdated(snapshot) => Some(snapshot),
                _ => None,
            })
            .unwrap();
        let source = events
            .iter()
            .find(|event| matches!(event.msg, EventMsg::UserMessage(_)))
            .unwrap();
        assert_eq!(first.memories.len(), 1);
        assert_eq!(first.memories[0].value, original);
        assert_eq!(first.memories[0].source_log_position, source.log_position);
        assert!(agent_text(&events).contains("普通话"));
        assert!(!events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::ToolCallBegin(_))));
        assert!(events.iter().any(|event| matches!(&event.msg, EventMsg::TokenCount(count) if count.usage.input_tokens == 7)));

        let repeated = client.turn(original, Some("alice")).await;
        assert!(!repeated
            .iter()
            .any(|event| matches!(event.msg, EventMsg::PersonalMemoryUpdated(_))));
        assert!(
            agent_text(&client.turn("有空我长期关注 Rust", Some("alice")).await)
                .contains("长期关注 Rust")
        );
        let corrected = agent_text(&client.turn("改用粤语回复", Some("alice")).await);
        assert!(corrected.contains("粤语"));
        assert!(corrected.contains("长期关注 Rust"));
        assert!(!corrected.contains("普通话"));

        assert_eq!(
            agent_text(&client.turn("开始吧", Some("bob")).await),
            "no personal memory"
        );
        assert!(agent_text(&client.turn("提取服务故障", Some("alice")).await).contains("粤语"));
        client
            .settings(ThreadSettings {
                personal_memory: Some(false),
                ..Default::default()
            })
            .await;
        assert_eq!(
            agent_text(&client.turn("提取服务故障", Some("alice")).await),
            "no personal memory"
        );
    }

    #[tokio::test]
    async fn personal_memory_survives_sqlite_resume_and_history_compaction() {
        use tapestry_protocol::{MemoryCompression, MemoryCompressionMode};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let settings = ThreadSettings {
            personal_memory: Some(true),
            memory_compression: Some(MemoryCompression {
                mode: MemoryCompressionMode::Truncate,
                trigger_bytes: 100,
                target_bytes: 50,
            }),
            ..Default::default()
        };
        let (thread, handle) = TapestryThread::builder(Arc::new(PersonalMemoryModel), test_tools())
            .event_store(Arc::new(
                crate::SqliteEventStore::open(&path).await.unwrap(),
            ))
            .spawn();
        let thread_id = handle.thread_id();
        let mut client = Client::new(handle).await;
        client
            .send(Command::UpdateSettings {
                settings: settings.clone(),
            })
            .await;
        let prior = client.turn("今后请用普通话回复", None).await;
        drop(client);
        thread.join().await.unwrap();

        let store = Arc::new(crate::SqliteEventStore::open(&path).await.unwrap());
        let (_thread, handle) =
            TapestryThread::builder(Arc::new(PersonalMemoryModel), test_tools())
                .event_store(store)
                .resume(thread_id)
                .await
                .unwrap();
        let mut client = Client::after(handle, prior.last().unwrap().log_position).await;
        client.send(Command::UpdateSettings { settings }).await;
        let follow_up = client.turn("继续", None).await;
        assert!(follow_up.iter().any(|event| matches!(&event.msg, EventMsg::HistoryCompacted(checkpoint) if checkpoint.retained_from > prior.last().unwrap().log_position)));
        assert!(agent_text(&follow_up).contains("普通话"));
        assert!(!follow_up
            .iter()
            .any(|event| matches!(event.msg, EventMsg::PersonalMemoryUpdated(_))));
    }

    #[tokio::test]
    async fn named_user_is_rendered_for_model() {
        let mut c = Client::spawn(Arc::new(MockLlm)).await;
        c.configure().await;
        let events = c.turn("hi", Some("alice")).await;
        assert_eq!(agent_text(&events), "Echo: alice: hi");
    }

    #[tokio::test]
    async fn invalid_user_name_errors_and_leaves_history() {
        let mut c = Client::spawn(Arc::new(HistoryCountModel)).await;
        c.configure_without_time_context().await;
        for bad in ["", "   ", "a\nb"] {
            let events = c.turn("hi", Some(bad)).await;
            assert!(
                matches!(events.last().unwrap().msg, EventMsg::Error(_)),
                "{bad:?}"
            );
            assert!(!events
                .iter()
                .any(|e| matches!(e.msg, EventMsg::TurnStarted(_))));
        }
        assert_eq!(agent_text(&c.turn("ok", None).await), "items=1");
    }

    #[tokio::test]
    async fn interrupt_reports_enum_reason() {
        let mut c = Client::spawn(Arc::new(MockLlm)).await;
        let events = c.send(Command::Interrupt).await;
        match &events.last().unwrap().msg {
            EventMsg::TurnAborted(a) => assert_eq!(a.reason, TurnAbortReason::Interrupted),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn agent_name_setting_updates_system_prompt() {
        let mut c = Client::spawn(Arc::new(PromptEcho)).await;
        c.configure().await;
        assert_eq!(agent_text(&c.turn("x", None).await), "");

        c.settings(ThreadSettings {
            agent_name: Some("planner".into()),
            ..Default::default()
        })
        .await;
        let text = agent_text(&c.turn("x", None).await);
        assert!(text.contains("planner"));
    }

    #[tokio::test]
    async fn thread_injects_time_context_once_per_day_and_honors_setting() {
        /// Echoes how many time-context entries the request history holds.
        struct ContextCountModel;
        #[async_trait::async_trait]
        impl Llm for ContextCountModel {
            async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
                let n = request_history(&request)
                    .iter()
                    .filter(|i| matches!(i, ConversationItem::EnvironmentContext(_)))
                    .count();
                Ok(ModelResponse {
                    content: Some(n.to_string()),
                    tool_calls: vec![],
                    usage: Default::default(),
                })
            }
        }

        let clock = Arc::new(FixedClock::new("2026-11-04", "UTC"));
        let (_t, handle) = TapestryThread::spawn_with_clock(
            Arc::new(ContextCountModel),
            test_tools(),
            clock.clone(),
        );
        let mut c = Client::new(handle).await;
        c.configure().await;
        assert_eq!(agent_text(&c.turn("a", None).await), "1");
        assert_eq!(agent_text(&c.turn("b", None).await), "1");
        clock.set("2026-11-05", "UTC");
        assert_eq!(agent_text(&c.turn("c", None).await), "2");

        c.settings(ThreadSettings {
            include_time_context: Some(false),
            ..Default::default()
        })
        .await;
        // Disabling after a send appends one "unavailable" entry.
        assert_eq!(agent_text(&c.turn("d", None).await), "3");
        assert_eq!(agent_text(&c.turn("e", None).await), "3");
    }

    #[tokio::test]
    async fn turn_error_carries_turn_id_and_repairs_history() {
        let mut c = Client::spawn(Arc::new(FailingModel)).await;
        c.configure().await;
        let events = c.turn("hi", None).await;
        let started = events
            .iter()
            .find(|e| matches!(e.msg, EventMsg::TurnStarted(_)))
            .unwrap();
        let error = events.last().unwrap();
        assert!(matches!(error.msg, EventMsg::Error(_)));
        assert!(error.turn_id.is_some());
        assert_eq!(error.turn_id, started.turn_id);
    }

    #[tokio::test]
    async fn after_step_errors_are_recorded_for_the_submission() {
        let model: Arc<dyn Llm> = Arc::new(MockLlm);
        let agent = AgentLoop::new(model.clone(), test_tools()).with_middleware(Arc::new(
            ThreadMiddleware {
                tool_calls: Arc::new(AtomicUsize::new(0)),
                fail_before_model: false,
                fail_after_step: true,
            },
        ));
        let (_thread, handle) = TapestryThread::builder(model, test_tools())
            .agent_loop(agent)
            .spawn();
        let mut client = Client::new(handle.clone()).await;
        client.configure_without_time_context().await;
        let submission = handle
            .submit(Command::StartTurn {
                content: "hello".into(),
                name: None,
                turn_id: None,
            })
            .await
            .unwrap();
        let events = tokio::time::timeout(
            Duration::from_secs(5),
            client.events.collect_events_for(submission),
        )
        .await
        .expect("no terminal event")
        .unwrap();

        let error = events
            .iter()
            .find(|event| matches!(event.msg, EventMsg::Error(_)))
            .unwrap();
        assert_eq!(error.id, submission);
        assert!(error.turn_id.is_some());
        assert!(matches!(
            &error.msg,
            EventMsg::Error(error) if error.message.contains("after_step")
        ));
        assert!(!events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::TurnComplete(_))));
    }

    #[tokio::test]
    async fn middleware_state_persists_across_turns_without_extra_events() {
        let model: Arc<dyn Llm> = Arc::new(RecordingModel::default());
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let agent = AgentLoop::new(model.clone(), test_tools()).with_middleware(Arc::new(
            ThreadMiddleware {
                tool_calls: tool_calls.clone(),
                fail_before_model: false,
                fail_after_step: false,
            },
        ));
        let (_thread, handle) = TapestryThread::builder(model, test_tools())
            .agent_loop(agent)
            .spawn();
        let mut client = Client::new(handle).await;
        client.configure_without_time_context().await;

        let first = client.turn("tool:echo", None).await;
        let second = client.turn("tool:echo", None).await;

        assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
        for events in [first, second] {
            assert_eq!(events.len(), 14);
            assert!(!events
                .iter()
                .any(|event| matches!(event.msg, EventMsg::Error(_))));
            assert!(matches!(
                events.last().unwrap().msg,
                EventMsg::TurnComplete(_)
            ));
        }
    }

    struct ThreadPolicy {
        deps: ReactAgent,
    }

    #[async_trait::async_trait]
    impl Agent for ThreadPolicy {
        fn model(&self) -> &Arc<dyn Llm> {
            self.deps.model()
        }

        fn tools(&self) -> &Arc<crate::ToolRegistry> {
            self.deps.tools()
        }

        fn middlewares(&self) -> &[Arc<dyn crate::Middleware>] {
            self.deps.middlewares()
        }

        fn skills(&self) -> &Arc<crate::skills::Skills> {
            self.deps.skills()
        }

        async fn forward(
            &mut self,
            _ctx: &mut crate::agent::TurnContext<'_>,
        ) -> Result<TurnOutcome, CoreError> {
            Ok(TurnOutcome {
                finish: FinishReason::ExceedMaxIters,
                last_agent_message: Some("selected by policy".into()),
            })
        }
    }

    #[tokio::test]
    async fn thread_uses_custom_forward_from_agent_loop_factory() {
        let model: Arc<dyn Llm> = Arc::new(MockLlm);
        let loop_with_policy = AgentLoop::new(model.clone(), test_tools()).with_agent_factory(
            |model, tools, middlewares, skills, _| {
                Box::new(ThreadPolicy {
                    deps: ReactAgent::new(model, tools, middlewares, skills),
                })
            },
        );
        let (_thread, handle) = TapestryThread::builder(model, test_tools())
            .agent_loop(loop_with_policy)
            .spawn();
        let mut client = Client::new(handle.clone()).await;
        client.configure_without_time_context().await;
        let submission = handle
            .submit(Command::StartTurn {
                content: "hello".into(),
                name: None,
                turn_id: None,
            })
            .await
            .unwrap();
        let events = tokio::time::timeout(
            Duration::from_secs(5),
            client.events.collect_events_for(submission),
        )
        .await
        .expect("no terminal event")
        .unwrap();

        assert!(events.iter().any(|event| {
            event.id == submission
                && matches!(
                    &event.msg,
                    EventMsg::TurnComplete(complete)
                        if complete.finish_reason == FinishReason::ExceedMaxIters
                            && complete.last_agent_message.as_deref() == Some("selected by policy")
                )
        }));
        assert!(!events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::Error(_))));
    }

    #[tokio::test]
    async fn two_subscribers_each_receive_the_whole_turn() {
        let (_t, handle) = TapestryThread::spawn(Arc::new(MockLlm), test_tools());
        let mut first = Client::new(handle.clone()).await;
        let mut second = handle.subscribe(0).await.unwrap();
        first.configure().await;
        let id = handle
            .submit(Command::StartTurn {
                content: "tool:echo".into(),
                name: None,
                turn_id: None,
            })
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            first.events.collect_events_for(id),
            second.collect_events_for(id)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        // `first` already consumed the configuration events.
        assert_eq!(&b[b.len() - a.len()..], a.as_slice());
        assert!(a.iter().any(|e| matches!(e.msg, EventMsg::ToolCallEnd(_))));
        assert!(matches!(a.last().unwrap().msg, EventMsg::TurnComplete(_)));
        let positions: Vec<_> = b.iter().map(|e| e.log_position).collect();
        assert_eq!(positions, (1..=b.len() as u64).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn store_failure_ends_submission_and_thread_keeps_running() {
        let store = Arc::new(FlakyStore::default());
        let (_t, handle) = TapestryThread::builder(Arc::new(MockLlm), test_tools())
            .event_store(store.clone())
            .spawn();
        let mut c = Client::new(handle.clone()).await;
        c.configure_without_time_context().await;

        // turn_started, user, req_start, assistant(tool call), then fail.
        store.fail_after(4);
        let failed = handle
            .submit(Command::StartTurn {
                content: "tool:echo".into(),
                name: None,
                turn_id: None,
            })
            .await
            .unwrap();
        // Submissions are serial, so once the next one completes the failed
        // one has finished.
        store.heal();
        let events = c.turn("again", None).await;
        assert!(matches!(
            events.last().unwrap().msg,
            EventMsg::TurnComplete(_)
        ));
        assert!(!events
            .iter()
            .any(|e| e.id == failed && matches!(e.msg, EventMsg::Error(_))));

        let log = store.read_after(handle.thread_id(), 0).await.unwrap();
        let history = ConversationProjection::fold(&log).messages();
        let calls: Vec<_> = history
            .iter()
            .flat_map(|i| match i {
                ConversationItem::Assistant { tool_calls, .. } => tool_calls.clone(),
                _ => vec![],
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert!(history
            .iter()
            .any(|i| matches!(i, ConversationItem::ToolResult(r) if r.call_id == calls[0].id)));
    }

    #[tokio::test]
    async fn event_snapshot_read_failure_is_reported_without_calling_model() {
        let store = Arc::new(FlakyStore::default());
        let model = Arc::new(RecordingModel::default());
        let (_thread, handle) = TapestryThread::builder(model.clone(), test_tools())
            .event_store(store.clone())
            .spawn();
        let mut client = Client::new(handle).await;
        client.configure_without_time_context().await;

        store.fail_next_read();
        let events = client.turn("hello", None).await;

        let error = events
            .iter()
            .find(|event| matches!(event.msg, EventMsg::Error(_)))
            .expect("thread should report the failed snapshot read");
        assert!(
            events.iter().all(|event| event.id == error.id),
            "error must retain submission id"
        );
        assert!(matches!(
            &error.msg,
            EventMsg::Error(error) if error.message.contains("read unavailable")
        ));
        assert!(events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::ModelRequestStarted(_))));
        assert!(model.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_reminder_append_does_not_fall_back_to_another_model_request() {
        let store = Arc::new(FlakyStore::default());
        let model = Arc::new(RecordingModel::default());
        let (_thread, handle) = TapestryThread::builder(model.clone(), test_tools())
            .event_store(store.clone())
            .spawn();
        let mut client = Client::new(handle).await;
        client.configure_without_time_context().await;
        client
            .settings(ThreadSettings {
                max_tool_iterations: Some(1),
                ..Default::default()
            })
            .await;

        // The forced-finish reminder is the ninth append in this turn.
        store.fail_once_after(8);
        let events = client.turn("tool:echo", None).await;

        let error = events
            .iter()
            .find(|event| matches!(event.msg, EventMsg::Error(_)))
            .expect("thread should report the failed reminder append");
        assert!(events.iter().all(|event| event.id == error.id));
        assert!(matches!(
            &error.msg,
            EventMsg::Error(error) if error.message.contains("disk full")
        ));
        assert!(events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::ModelRequestStarted(_))));
        assert!(!events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::SystemReminder(_))));
        assert_eq!(model.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn injected_store_receives_every_event() {
        let store = Arc::new(InMemoryEventStore::new());
        let (_t, handle) = TapestryThread::builder(Arc::new(MockLlm), test_tools())
            .event_store(store.clone())
            .spawn();
        let mut c = Client::new(handle.clone()).await;
        c.configure().await;
        let events = c.turn("hi", None).await;
        let stored = store.read_after(handle.thread_id(), 0).await.unwrap();
        assert_eq!(stored.last(), events.last());
    }

    #[tokio::test]
    async fn live_history_equals_refolded_log() {
        let store = Arc::new(InMemoryEventStore::new());
        let model = Arc::new(RecordingModel::default());
        let clock = Arc::new(FixedClock::new("2026-11-04", "UTC"));
        let (_t, handle) = TapestryThread::builder(model.clone(), test_tools())
            .event_store(store.clone())
            .clock(clock)
            .spawn();
        let mut c = Client::new(handle.clone()).await;
        c.configure().await;
        c.turn("tool:echo first", None).await;
        c.turn("plain", Some("alice")).await;

        let log = store.read_after(handle.thread_id(), 0).await.unwrap();
        let folded = ConversationProjection::fold(&log).messages();
        model.requests.lock().unwrap().clear();
        c.turn("next", None).await;
        let captured = model.requests.lock().unwrap()[0].clone();
        let request = request_history(&captured);
        assert_eq!(&request[..folded.len()], folded.as_slice());
        assert_eq!(request.len(), folded.len() + 1);
        assert_eq!(&captured.events[..log.len()], log.as_slice());
        assert!(matches!(
            captured.events.last().map(|event| &event.msg),
            Some(EventMsg::ModelRequestStarted(_))
        ));
        assert_eq!(captured.events.len(), log.len() + 3);
        assert!(
            store.read_after(handle.thread_id(), 0).await.unwrap().len() > captured.events.len()
        );
    }

    #[tokio::test]
    async fn consumed_reminders_remain_in_the_log_but_not_in_later_messages() {
        let store = Arc::new(InMemoryEventStore::new());
        let model = Arc::new(RecordingModel::default());
        let (_thread, handle) = TapestryThread::builder(model.clone(), test_tools())
            .event_store(store.clone())
            .spawn();
        let mut client = Client::new(handle).await;
        client.configure_without_time_context().await;
        client
            .settings(ThreadSettings {
                max_tool_iterations: Some(1),
                ..Default::default()
            })
            .await;

        client.turn("tool:echo", None).await;
        client.turn("plain", None).await;

        let next = model.requests.lock().unwrap()[2].clone();
        assert_eq!(
            next.events
                .iter()
                .filter(|event| matches!(event.msg, EventMsg::SystemReminder(_)))
                .count(),
            1
        );
        let reminder_text =
            render_system_reminder(&tapestry_protocol::SystemReminder::ToolLimitReached);
        assert!(OpenAiFormatter
            .format(&next.events)
            .iter()
            .all(|message| message.content.first_text() != Some(reminder_text.as_str())));

        let stored = store
            .read_after(client.handle.thread_id(), 0)
            .await
            .unwrap();
        assert!(stored
            .iter()
            .any(|event| matches!(event.msg, EventMsg::SystemReminder(_))));
        assert!(!ConversationProjection::fold(&stored)
            .messages()
            .iter()
            .any(|item| matches!(item, ConversationItem::SystemReminder(_))));
    }

    #[tokio::test]
    async fn invalid_memory_settings_are_rejected_before_configuring() {
        use tapestry_protocol::{MemoryCompression, MemoryCompressionMode};

        let mut client = Client::spawn(Arc::new(MockLlm)).await;
        let events = client
            .send(Command::UpdateSettings {
                settings: ThreadSettings {
                    memory_compression: Some(MemoryCompression {
                        mode: MemoryCompressionMode::Truncate,
                        trigger_bytes: 100,
                        target_bytes: 100,
                    }),
                    ..Default::default()
                },
            })
            .await;
        assert!(matches!(events.last().unwrap().msg, EventMsg::Error(_)));
        assert!(matches!(
            client.configure().await.last().unwrap().msg,
            EventMsg::SessionConfigured(_)
        ));
    }

    #[tokio::test]
    async fn truncate_retains_recent_tool_turn_and_replays_checkpoint_after_resume() {
        use tapestry_protocol::{MemoryCompression, MemoryCompressionMode};

        let store = Arc::new(InMemoryEventStore::new());
        let model = Arc::new(RecordingModel::default());
        let (thread, handle) = TapestryThread::builder(model.clone(), test_tools())
            .event_store(store.clone())
            .spawn();
        let thread_id = thread.thread_id();
        let mut client = Client::new(handle).await;
        client.configure_without_time_context().await;
        // Configure once older data already exists to exercise existing sessions.
        client.turn(&"obsolete".repeat(200), None).await;
        let recent = client.turn("tool:echo", None).await;
        let recent_history = ConversationProjection::fold(&recent).messages();
        let recent_bytes: usize = recent_history
            .iter()
            .map(|item| serde_json::to_vec(item).unwrap().len())
            .sum();
        client
            .settings(ThreadSettings {
                memory_compression: Some(MemoryCompression {
                    mode: MemoryCompressionMode::Truncate,
                    trigger_bytes: recent_bytes + 100,
                    target_bytes: recent_bytes + 1,
                }),
                ..Default::default()
            })
            .await;

        let next = client.turn("follow-up", None).await;
        assert_eq!(agent_text(&next), "Echo: follow-up");
        let request = model.requests.lock().unwrap().last().unwrap().clone();
        let history = request_history(&request);
        assert_eq!(&history[..recent_history.len()], &recent_history);
        assert_eq!(
            history.last(),
            Some(&ConversationItem::user(None, "follow-up"))
        );
        let checkpoint = next
            .iter()
            .find_map(|event| match &event.msg {
                EventMsg::HistoryCompacted(checkpoint) => Some(checkpoint),
                _ => None,
            })
            .unwrap();
        assert_eq!(checkpoint.retained_from, recent[0].log_position);
        assert!(checkpoint.summary.is_none());
        let log = store.read_after(thread_id, 0).await.unwrap();
        assert!(ConversationProjection::fold(&log).messages().iter().any(
            |item| matches!(item, ConversationItem::User { content, .. } if content.starts_with("obsolete"))
        ));

        drop(client);
        thread.join().await.unwrap();
        let resumed_model = Arc::new(RecordingModel::default());
        let (_thread, handle) = TapestryThread::builder(resumed_model.clone(), test_tools())
            .event_store(store)
            .resume(thread_id)
            .await
            .unwrap();
        let mut resumed = Client::after(handle, log.last().unwrap().log_position).await;
        resumed.configure_without_time_context().await;
        resumed.turn("after restart", None).await;
        let resumed_request = resumed_model
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(
            resumed_request.events[0].log_position,
            checkpoint.retained_from
        );
        let history = request_history(&resumed_request);
        assert_eq!(&history[..recent_history.len()], &recent_history);
        assert_eq!(
            history.last(),
            Some(&ConversationItem::user(None, "after restart"))
        );
    }

    #[tokio::test]
    async fn resumed_thread_continues_history_and_log_position() {
        let store = Arc::new(InMemoryEventStore::new());
        let (thread, handle) = TapestryThread::builder(Arc::new(HistoryCountModel), test_tools())
            .event_store(store.clone())
            .spawn();
        let thread_id = thread.thread_id();
        let mut c = Client::new(handle).await;
        c.configure_without_time_context().await;
        assert_eq!(agent_text(&c.turn("one", None).await), "items=1");
        drop((thread, c));

        store
            .append(
                thread_id,
                NewEvent {
                    id: SubmissionId::new(),
                    turn_id: None,
                    timestamp_ms: 10,
                    msg: EventMsg::SystemReminder(tapestry_protocol::SystemReminderEvent {
                        reminder: tapestry_protocol::SystemReminder::ToolLimitReached,
                    }),
                },
            )
            .await
            .unwrap();
        let last_log_position = store.read_after(thread_id, 0).await.unwrap().len() as u64;
        let resumed_model = Arc::new(RecordingModel::default());
        let (resumed, handle) = TapestryThread::builder(resumed_model.clone(), test_tools())
            .event_store(store.clone())
            .resume(thread_id)
            .await
            .unwrap();
        assert_eq!(resumed.thread_id(), thread_id);
        let mut c = Client::after(handle, last_log_position).await;
        c.configure_without_time_context().await;
        let events = c.turn("two", None).await;
        assert_eq!(agent_text(&events), "Echo: two");
        let request = resumed_model.requests.lock().unwrap()[0].clone();
        assert!(request
            .events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::SystemReminder(_))));
        let reminder_text =
            render_system_reminder(&tapestry_protocol::SystemReminder::ToolLimitReached);
        assert!(OpenAiFormatter
            .format(&request.events)
            .iter()
            .all(|message| message.content.first_text() != Some(reminder_text.as_str())));
        let log = store.read_after(thread_id, 0).await.unwrap();
        assert!(!ConversationProjection::fold(&log)
            .messages()
            .iter()
            .any(|item| matches!(item, ConversationItem::SystemReminder(_))));
        let positions: Vec<_> = log.iter().map(|e| e.log_position).collect();
        assert_eq!(positions, (1..=log.len() as u64).collect::<Vec<_>>());
        // The resumed thread's first event directly follows the old log.
        assert!(matches!(
            log[last_log_position as usize].msg,
            EventMsg::SessionConfigured(_)
        ));
        assert_eq!(events.last().unwrap().log_position, log.len() as u64);
    }

    #[tokio::test]
    async fn resumed_thread_is_unconfigured() {
        let store = Arc::new(InMemoryEventStore::new());
        let (thread, handle) = TapestryThread::builder(Arc::new(MockLlm), test_tools())
            .event_store(store.clone())
            .spawn();
        let mut c = Client::new(handle).await;
        c.configure().await;
        c.turn("hi", None).await;
        let thread_id = thread.thread_id();
        drop((thread, c));

        let (_t, handle) = TapestryThread::builder(Arc::new(MockLlm), test_tools())
            .event_store(store)
            .resume(thread_id)
            .await
            .unwrap();
        let mut c = Client::new(handle).await;
        let events = c.turn("again", None).await;
        assert!(matches!(events.last().unwrap().msg, EventMsg::Error(_)));
    }
    use crate::engine::{AgentEngine, AgentEngineBuilder, AgentProfile, EngineConfig};

    /// Starts an engine-backed thread and returns a [`Client`] for it.
    async fn engine_client(
        engine: &Arc<AgentEngine>,
        profile: Option<&str>,
    ) -> Result<Client, CoreError> {
        let (_thread, handle) = engine.thread_builder(profile)?.spawn();
        Ok(Client::new(handle).await)
    }

    #[tokio::test]
    async fn engine_overrides_model_set_by_thread_updatesettings() {
        let engine = AgentEngineBuilder::new(Arc::new(PromptEcho))
            .config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("A".into()),
                    model: Some("engine-model".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let mut c = engine_client(&engine, None).await.unwrap();
        let events = c
            .send(Command::UpdateSettings {
                settings: ThreadSettings {
                    system_prompt: Some("B".into()),
                    model: Some("thread-model".into()),
                    ..Default::default()
                },
            })
            .await;
        match events.last().map(|e| &e.msg) {
            Some(EventMsg::SessionConfigured(e)) => assert_eq!(e.model, "engine-model"),
            other => panic!("unexpected {other:?}"),
        }
        let events = c.turn("hi", None).await;
        assert_eq!(agent_text(&events), "A");
    }

    #[tokio::test]
    async fn engine_hot_reload_takes_effect_only_from_the_next_turn() {
        let engine = AgentEngineBuilder::new(Arc::new(PromptEcho))
            .config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("A".into()),
                    model: Some("m".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let mut c = engine_client(&engine, None).await.unwrap();
        c.send(Command::UpdateSettings {
            settings: ThreadSettings::default(),
        })
        .await;
        let first = c.turn("one", None).await;
        assert_eq!(agent_text(&first), "A");

        engine
            .update_config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("C".into()),
                    model: Some("m".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let second = c.turn("two", None).await;
        assert_eq!(agent_text(&second), "C");
    }

    #[tokio::test]
    async fn starting_a_thread_with_an_unknown_profile_fails() {
        let engine = AgentEngineBuilder::new(Arc::new(MockLlm))
            .build()
            .await
            .unwrap();
        assert!(matches!(
            engine.thread_builder(Some("missing")),
            Err(CoreError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn removing_a_threads_profile_fails_its_next_turn_but_the_thread_keeps_running() {
        let mut agents = std::collections::BTreeMap::new();
        agents.insert("coder".to_owned(), crate::engine::AgentProfile::default());
        let engine = AgentEngineBuilder::new(Arc::new(MockLlm))
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let mut c = engine_client(&engine, Some("coder")).await.unwrap();
        c.send(Command::UpdateSettings {
            settings: ThreadSettings {
                model: Some("mock-model".into()),
                ..Default::default()
            },
        })
        .await;

        engine.update_config(EngineConfig::default()).unwrap();

        let events = c.turn("hi", None).await;
        assert!(matches!(events.last().unwrap().msg, EventMsg::Error(_)));

        // The thread keeps processing later submissions.
        let events = c.send(Command::Interrupt).await;
        assert!(matches!(
            events.last().unwrap().msg,
            EventMsg::TurnAborted(_)
        ));
    }

    #[tokio::test]
    async fn two_threads_from_the_same_engine_share_the_llm_and_tool_specs() {
        let engine = AgentEngineBuilder::new(Arc::new(MockLlm))
            .tool(Arc::new(EchoTool))
            .build()
            .await
            .unwrap();
        let mut a = engine_client(&engine, None).await.unwrap();
        let mut b = engine_client(&engine, None).await.unwrap();
        a.configure().await;
        b.configure().await;
        let events_a = a.turn("tool:echo hi", None).await;
        let events_b = b.turn("tool:echo hi", None).await;
        let begin_name = |events: &[Event]| {
            events
                .iter()
                .find_map(|event| match &event.msg {
                    EventMsg::ToolCallBegin(begin) => Some(begin.tool_name.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(begin_name(&events_a), begin_name(&events_b));
    }

    #[tokio::test]
    async fn custom_agent_kind_drives_the_turn_through_a_profile() {
        struct PlannerAgent(ReactAgent);
        #[async_trait::async_trait]
        impl Agent for PlannerAgent {
            fn model(&self) -> &Arc<dyn Llm> {
                self.0.model()
            }
            fn tools(&self) -> &Arc<crate::ToolRegistry> {
                self.0.tools()
            }
            fn middlewares(&self) -> &[Arc<dyn crate::Middleware>] {
                self.0.middlewares()
            }
            fn skills(&self) -> &Arc<crate::skills::Skills> {
                self.0.skills()
            }
            async fn forward(
                &mut self,
                ctx: &mut crate::agent::TurnContext<'_>,
            ) -> Result<TurnOutcome, CoreError> {
                let message_id = tapestry_protocol::MessageId::new();
                ctx.recorder
                    .record(EventMsg::AssistantMessageStart(
                        tapestry_protocol::AssistantMessageStartEvent { message_id },
                    ))
                    .await?;
                ctx.recorder
                    .record(EventMsg::AssistantMessage(
                        tapestry_protocol::AssistantMessageEvent {
                            message_id,
                            content: Some("planner handled this".into()),
                            tool_calls: Vec::new(),
                        },
                    ))
                    .await?;
                Ok(TurnOutcome {
                    finish: FinishReason::Completed,
                    last_agent_message: Some("planner handled this".into()),
                })
            }
        }

        let mut agents = std::collections::BTreeMap::new();
        agents.insert(
            "planner_profile".to_owned(),
            crate::engine::AgentProfile {
                kind: Some("planner".into()),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(Arc::new(MockLlm))
            .agent_kind("planner", |model, tools, middlewares, skills, _| {
                Box::new(PlannerAgent(ReactAgent::new(
                    model,
                    tools,
                    middlewares,
                    skills,
                )))
            })
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let mut c = engine_client(&engine, Some("planner_profile"))
            .await
            .unwrap();
        c.configure().await;
        let events = c.turn("hi", None).await;
        assert_eq!(agent_text(&events), "planner handled this");
    }
}

#[cfg(test)]
mod managed_session_tests {
    use super::*;
    use crate::MockLlm;
    use tapestry_protocol::ThreadSettings;

    fn builder(store: Arc<dyn EventStore>, agent: &str) -> ThreadBuilder {
        TapestryThread::builder(Arc::new(MockLlm), Arc::new(ToolRegistry::new()))
            .event_store(store)
            .agent_namespace(agent)
    }

    fn settings() -> ThreadSettings {
        ThreadSettings {
            model: Some("mock-model".into()),
            include_time_context: Some(false),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn child_inherits_identity_without_inheriting_parent_history() {
        let store = Arc::new(InMemoryEventStore::new());
        let session_id = ThreadId::new();
        let task_id = TurnId::new();
        let identity = TurnIdentity {
            session_id,
            task_id,
        };
        let (parent, parent_handle, submission) = builder(store.clone(), "parent")
            .start_session(
                Some(session_id),
                Some(task_id),
                settings(),
                "parent secret".into(),
                None,
            )
            .await
            .unwrap();
        let mut events = parent_handle.subscribe(0).await.unwrap();
        events.collect_events_for(submission).await.unwrap();
        assert!(matches!(
            builder(store.clone(), "parent")
                .prepare_session(Some(session_id), None)
                .await,
            Err(CoreError::TurnInProgress)
        ));
        let (child, child_handle, submission) = identity
            .start_child(
                builder(store.clone(), "child"),
                settings(),
                "child message".into(),
                None,
            )
            .await
            .unwrap();
        let mut events = child_handle.subscribe(0).await.unwrap();
        let events = events.collect_events_for(submission).await.unwrap();
        let users: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.msg {
                EventMsg::UserMessage(message) => Some(message.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, ["child message"]);
        assert!(events
            .iter()
            .filter(|event| event.id == submission)
            .all(|event| event.thread_id == session_id && event.turn_id == Some(task_id)));
        drop(child_handle);
        child.join().await.unwrap();
        drop(parent_handle);
        parent.join().await.unwrap();
        assert!(matches!(
            builder(store, "parent")
                .prepare_session(Some(session_id), Some(task_id))
                .await,
            Err(CoreError::DuplicateTask)
        ));
    }

    #[tokio::test]
    async fn identity_can_be_explicitly_propagated_to_spawned_work() {
        let identity = TurnIdentity {
            session_id: ThreadId::new(),
            task_id: TurnId::new(),
        };
        let observed = tokio::spawn(identity.scope(async { TurnIdentity::current() }))
            .await
            .unwrap();
        assert_eq!(observed, Some(identity));
        assert_eq!(TurnIdentity::current(), None);
    }
}
