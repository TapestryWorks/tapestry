use std::sync::Arc;

use tapestry_protocol::{
    AssistantMessageEvent, AssistantMessageStartEvent, Event, EventMsg, ModelRequest,
    ModelRequestCompletedEvent, ModelResponse, SystemReminder, SystemReminderEvent, TokenUsage,
    ToolCall, TurnId,
};

use crate::agent::{Agent, AgentConfig};
use crate::error::CoreError;
use crate::middleware::{AuxiliaryModelCall, HookCtx};
use crate::recorder::Recorder;
use crate::reminder::ReminderQueue;
use crate::turn::{StreamedMessage, TurnStep};

/// Mutable state belonging to one running turn.
pub struct TurnContext<'a> {
    pub recorder: &'a mut Recorder,
    pub config: &'a AgentConfig,
    pub turn_id: TurnId,
    /// First scheduler step for this turn; default at [`TurnContext::new`], then mutable by `before_turn`.
    pub initial_step: TurnStep,
    iteration: u32,
    model_calls: u64,
    pub(crate) usage: TokenUsage,
    pub(crate) model_iteration_started: bool,
    pub(crate) personal_memory_source: Option<Event>,
    pending_tool_calls: Option<Vec<ToolCall>>,
    reminders: Arc<ReminderQueue>,
}

impl<'a> TurnContext<'a> {
    pub fn new(recorder: &'a mut Recorder, config: &'a AgentConfig, turn_id: TurnId) -> Self {
        let reminders = Arc::new(ReminderQueue::default());
        let initial_step = Self::initial_call_model_step(0, config, &reminders);
        Self {
            recorder,
            config,
            turn_id,
            iteration: 0,
            model_calls: 0,
            usage: TokenUsage::default(),
            model_iteration_started: false,
            initial_step,
            personal_memory_source: None,
            pending_tool_calls: None,
            reminders,
        }
    }

    pub(crate) fn restore_iteration(&mut self, iteration: u32, usage: TokenUsage) {
        self.iteration = iteration;
        self.model_calls = u64::from(iteration);
        self.usage = usage;
        self.initial_step = self.default_initial_step();
    }

    /// Capture routing identity for downstream requests or spawned work.
    pub fn identity(&self) -> crate::TurnIdentity {
        crate::TurnIdentity {
            session_id: self.recorder.session_id(),
            task_id: self.turn_id,
        }
    }

    /// Default first scheduler step for [`TurnContext::iteration`]; queues a limit reminder when tools are disallowed.
    pub fn default_initial_step(&self) -> TurnStep {
        Self::initial_call_model_step(self.iteration(), self.config, &self.reminders)
    }

    fn initial_call_model_step(
        iteration: u32,
        config: &AgentConfig,
        reminders: &ReminderQueue,
    ) -> TurnStep {
        let allow_tools = iteration < config.max_tool_iterations;
        if !allow_tools {
            reminders.push(SystemReminder::ToolLimitReached);
        }
        TurnStep::CallModel { allow_tools }
    }

    /// Zero-based index of the next model call.
    pub fn iteration(&self) -> u32 {
        self.iteration
    }

    /// Number of model calls started in this turn.
    pub fn model_calls(&self) -> u64 {
        self.model_calls
    }

    /// Token usage summed over the model calls completed so far.
    pub fn usage(&self) -> TokenUsage {
        self.usage
    }

    pub fn hook_ctx(&self, iteration: Option<u32>) -> HookCtx<'a> {
        HookCtx::with_queue(
            self.recorder.session_id(),
            self.turn_id,
            iteration,
            self.config,
            Arc::clone(&self.reminders),
        )
    }

    pub(crate) async fn complete_auxiliary_model_call<A: Agent + ?Sized>(
        &mut self,
        agent: &A,
        request: ModelRequest,
        deadline: tokio::time::Instant,
        kind: AuxiliaryModelCall,
    ) -> Result<Option<ModelResponse>, CoreError> {
        let hook_ctx = self
            .hook_ctx(Some(request.iteration))
            .for_auxiliary_model_call(kind);
        for middleware in agent.middlewares() {
            middleware.before_model(&hook_ctx, &request.events).await?;
        }

        let span = self.recorder.trace_mut().map(|trace| match kind {
            AuxiliaryModelCall::MemoryCompaction => {
                trace.memory_summary(&self.config.model, request.iteration)
            }
            AuxiliaryModelCall::PersonalMemory => {
                trace.personal_memory(&self.config.model, request.iteration)
            }
        });
        let result = tokio::time::timeout_at(deadline, agent.model().complete(request)).await;
        if let Some((span, trace)) = span.zip(self.recorder.trace_mut()) {
            match &result {
                Ok(response) => trace.finish_model(span, response.as_ref().ok().map(|r| r.usage)),
                Err(_) => trace.finish_step(span, "timeout"),
            }
        }

        let Ok(Ok(response)) = result else {
            return Ok(None);
        };
        for middleware in agent.middlewares() {
            middleware.after_model(&hook_ctx, &response).await?;
        }
        Ok(Some(response))
    }

    /// Queue a reminder; it is recorded by the next [`TurnContext::flush_reminders`].
    pub fn remind(&self, reminder: SystemReminder) {
        self.reminders.push(reminder);
    }

    /// Record every queued reminder, in the order added, and return the events.
    ///
    /// A recorded reminder is consumed by the first `ModelRequestCompleted`
    /// after it, so drivers flush only where the next request should see it.
    pub async fn flush_reminders(&mut self) -> Result<Vec<Event>, CoreError> {
        let mut events = Vec::new();
        for reminder in self.reminders.drain() {
            events.push(
                self.recorder
                    .record(EventMsg::SystemReminder(SystemReminderEvent { reminder }))
                    .await?,
            );
        }
        Ok(events)
    }

    /// Whether pending tool calls are waiting to be executed.
    pub fn has_pending_tool_calls(&self) -> bool {
        self.pending_tool_calls.is_some()
    }

    /// Store tool calls that have not been executed. Existing pending calls must first be consumed.
    pub fn set_pending_tool_calls(&mut self, calls: Vec<ToolCall>) -> Result<(), CoreError> {
        if calls.is_empty() {
            return Err(CoreError::Internal(
                "cannot store empty pending tool calls".into(),
            ));
        }
        if self.pending_tool_calls.is_some() {
            return Err(CoreError::Internal("tool calls are already pending".into()));
        }
        self.pending_tool_calls = Some(calls);
        Ok(())
    }

    /// Consume the pending tool calls exactly once.
    pub fn take_pending_tool_calls(&mut self) -> Result<Vec<ToolCall>, CoreError> {
        self.pending_tool_calls
            .take()
            .ok_or_else(|| CoreError::Internal("no pending tool calls".into()))
    }

    /// Begin the model iteration identified by [`TurnContext::iteration`].
    pub fn begin_model_iteration(&mut self) -> Result<u32, CoreError> {
        let max_calls = u64::from(self.config.max_tool_iterations) + 1;
        if self.model_calls >= max_calls {
            return Err(CoreError::Internal(format!(
                "agent requested more than {max_calls} model calls"
            )));
        }
        if self.model_iteration_started {
            return Err(CoreError::Internal(
                "a model iteration has already started".into(),
            ));
        }
        self.model_iteration_started = true;
        Ok(self.iteration)
    }

    /// Record the current iteration's completion, add this call's usage to the
    /// turn total and advance the model-call counter.
    pub async fn finish_model_iteration(&mut self, usage: TokenUsage) -> Result<(), CoreError> {
        if !self.model_iteration_started {
            return Err(CoreError::Internal("no model iteration has started".into()));
        }
        self.model_iteration_started = false;
        let iteration = self.iteration;
        self.recorder
            .record(EventMsg::ModelRequestCompleted(
                ModelRequestCompletedEvent { iteration, usage },
            ))
            .await?;
        self.usage += usage;
        self.model_calls += 1;
        if let Some(next) = iteration.checked_add(1) {
            self.iteration = next;
        }
        Ok(())
    }

    pub async fn record_assistant_message(
        &mut self,
        streamed: Option<StreamedMessage>,
        content: Option<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Result<(), CoreError> {
        if content.is_none() && tool_calls.is_empty() {
            return Ok(());
        }
        let message_id = streamed
            .as_ref()
            .map(|message| message.message_id)
            .unwrap_or_default();
        if streamed.is_none() {
            self.recorder
                .record(EventMsg::AssistantMessageStart(
                    AssistantMessageStartEvent { message_id },
                ))
                .await?;
        }
        self.recorder
            .record(EventMsg::AssistantMessage(AssistantMessageEvent {
                message_id,
                content,
                tool_calls,
            }))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tapestry_protocol::{SessionId, TurnId};

    use super::*;
    use crate::clock::FixedClock;
    use crate::store::InMemoryEventStore;

    #[tokio::test]
    async fn model_iteration_counter_overflow_is_checked_without_wrapping() {
        let store = Arc::new(InMemoryEventStore::new());
        let clock = Arc::new(FixedClock::new("2026-11-23", "UTC"));
        let mut recorder = Recorder::new(store, clock, SessionId::new());
        let config = AgentConfig {
            max_tool_iterations: u32::MAX,
            ..AgentConfig::default()
        };
        let mut ctx = TurnContext::new(&mut recorder, &config, TurnId::new());
        ctx.iteration = u32::MAX;
        ctx.model_calls = u64::from(u32::MAX);

        assert_eq!(ctx.begin_model_iteration().unwrap(), u32::MAX);
        ctx.finish_model_iteration(TokenUsage::default())
            .await
            .unwrap();

        assert_eq!(ctx.model_calls(), u64::from(u32::MAX) + 1);
        assert_eq!(ctx.iteration(), u32::MAX);
        assert!(ctx.begin_model_iteration().is_err());
    }
}
