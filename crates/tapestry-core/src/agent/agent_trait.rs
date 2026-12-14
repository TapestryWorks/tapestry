use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use tapestry_protocol::{
    AssistantMessageDeltaEvent, AssistantMessageStartEvent, EventMsg, FinishReason, MessageId,
    ModelRequest, ModelRequestStartedEvent, ModelStreamItem, SystemReminder, TokenCountEvent,
    TokenUsage, ToolCall, ToolCallBeginEvent, ToolCallEndEvent, ToolCallStatus, ToolResult,
    TurnCompleteEvent, WarningEvent,
};

use crate::agent::AgentConfig;
use crate::error::CoreError;
use crate::middleware::{Middleware, ToolDecision};
use crate::model::Llm;
use crate::skill::Skills;
use crate::tool::Tools;
pub use crate::turn::{
    ReasoningOutput, StepOutput, StreamedMessage, TurnContext, TurnOutcome, TurnStep,
};

/// A per-turn ReAct agent.
///
/// The default [`Agent::forward`] is the only built-in scheduler. It calls
/// the overridable reasoning and tool methods through their middleware
/// wrappers; custom turn flows can override `forward` and still use
/// `forward_with_hooks` for turn hooks and completion events.
///
/// All middleware hooks run in registration order.
#[async_trait]
pub trait Agent: Send + Sync {
    fn model(&self) -> &Arc<dyn Llm>;

    fn tools(&self) -> &Arc<Tools>;

    fn middlewares(&self) -> &[Arc<dyn Middleware>];

    fn skills(&self) -> &Arc<Skills>;

    /// Consumes one model stream and records its text deltas.
    async fn reasoning(
        &self,
        ctx: &mut TurnContext<'_>,
        request: ModelRequest,
    ) -> Result<ReasoningOutput, CoreError> {
        let mut stream = self.model().stream(request).await?;
        let mut streamed: Option<StreamedMessage> = None;
        while let Some(item) = stream.next().await {
            match item? {
                ModelStreamItem::TextDelta { text } if text.is_empty() => {}
                ModelStreamItem::TextDelta { text } => {
                    let message_id = match &mut streamed {
                        Some(message) => {
                            message.text.push_str(&text);
                            message.message_id
                        }
                        None => {
                            let message_id = MessageId::new();
                            ctx.recorder
                                .record(EventMsg::AssistantMessageStart(
                                    AssistantMessageStartEvent { message_id },
                                ))
                                .await?;
                            streamed = Some(StreamedMessage {
                                message_id,
                                text: text.clone(),
                            });
                            message_id
                        }
                    };
                    ctx.recorder
                        .record(EventMsg::AssistantMessageDelta(
                            AssistantMessageDeltaEvent {
                                message_id,
                                delta: text,
                            },
                        ))
                        .await?;
                }
                ModelStreamItem::Completed { response } => {
                    return Ok(ReasoningOutput { response, streamed });
                }
            }
        }
        Err(CoreError::Model(
            "model stream ended without a final response".into(),
        ))
    }

    /// Records the request start, assembles the event snapshot, runs the
    /// read-only model hooks, then calls the overridable [`Agent::reasoning`].
    ///
    /// Reminders written before or by `before_model` are recorded before the
    /// snapshot is final, so this request delivers them. Reminders written by
    /// `after_model` stay queued for the driver to flush.
    async fn reasoning_with_hooks(
        &self,
        ctx: &mut TurnContext<'_>,
        allow_tools: bool,
    ) -> Result<ReasoningOutput, CoreError> {
        let iteration = ctx.iteration();
        ctx.recorder
            .record(EventMsg::ModelRequestStarted(ModelRequestStartedEvent {
                iteration,
                allow_tools,
            }))
            .await?;
        ctx.flush_reminders().await?;
        let mut events = ctx.recorder.model_events().await?;
        if let Some(policy) = ctx.config.memory_compression {
            let (window, summary_usage) =
                crate::memory::history_memory::compact(ctx, self, events, policy).await?;
            events = window;
            ctx.usage += summary_usage;
        }
        crate::memory::personal_memory::select_model_snapshot(
            &mut events,
            ctx.recorder.projection(),
            ctx.config.personal_memory,
        );
        let hook_ctx = ctx.hook_ctx(Some(iteration));
        for middleware in self.middlewares() {
            middleware.before_model(&hook_ctx, &events).await?;
        }
        events.extend(ctx.flush_reminders().await?);
        let tools = allow_tools.then(|| self.tools());
        let mut system_prompt = ctx.config.effective_system_prompt();
        if allow_tools {
            if let Some(catalog) = self.skills().catalog() {
                let prompt = system_prompt.get_or_insert_with(String::new);
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&catalog);
            }
        }
        let request = ModelRequest {
            system_prompt,
            events,
            tools: tools.map(|tools| tools.specs()).unwrap_or_default(),
            iteration,
        };
        let span = ctx
            .recorder
            .trace_mut()
            .map(|trace| trace.model(&ctx.config.model, iteration));
        let output = self.reasoning(ctx, request).await;
        if let Some((span, trace)) = span.zip(ctx.recorder.trace_mut()) {
            let usage = output.as_ref().ok().map(|output| output.response.usage);
            trace.finish_model(span, usage);
        }
        let output = output?;
        for middleware in self.middlewares() {
            middleware.after_model(&hook_ctx, &output.response).await?;
        }
        Ok(output)
    }

    /// Executes one tool call. This is the overridable, single-call execution
    /// point; event recording and middleware wrapping belong to
    /// [`Agent::acting_with_hooks`].
    async fn acting(&self, call: &ToolCall) -> ToolResult {
        match self.tools().get(&call.name) {
            Some(tool) => tool.execute(call).await,
            None => ToolResult::not_found(call),
        }
    }

    /// Executes a complete ordered batch, wrapping every call individually.
    ///
    /// A `ToolDecision::Skip` stops the remaining `before_tool` hooks for that
    /// call and substitutes its result; all `after_tool` hooks still run.
    async fn acting_with_hooks(
        &self,
        ctx: &mut TurnContext<'_>,
        calls: Vec<ToolCall>,
    ) -> Result<Vec<ToolResult>, CoreError> {
        let mut results = Vec::with_capacity(calls.len());
        for mut call in calls {
            let hook_ctx = ctx.hook_ctx(Some(ctx.iteration()));
            let original_id = call.id.clone();
            let original_name = call.name.clone();
            let mut decision = ToolDecision::Continue;
            for middleware in self.middlewares() {
                decision = middleware.before_tool(&hook_ctx, &mut call).await?;
                if matches!(decision, ToolDecision::Skip(_)) {
                    break;
                }
            }
            call.id = original_id;
            call.name = original_name;
            ctx.recorder
                .record(EventMsg::ToolCallBegin(ToolCallBeginEvent {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                }))
                .await?;

            let iteration = ctx.iteration();
            let span = ctx
                .recorder
                .trace_mut()
                .map(|trace| trace.tool(&call.name, call.id.as_str(), iteration));
            let started = Instant::now();
            let skipped = matches!(decision, ToolDecision::Skip(_));
            let mut result = match decision {
                ToolDecision::Skip(result) => result,
                ToolDecision::Continue => self.acting(&call).await,
            };
            let after_tool = async {
                for middleware in self.middlewares() {
                    middleware.after_tool(&hook_ctx, &call, &mut result).await?;
                }
                Ok::<(), CoreError>(())
            }
            .await;
            if let Some((span, trace)) = span.zip(ctx.recorder.trace_mut()) {
                let outcome = match (after_tool.is_ok(), result.status, skipped) {
                    (false, _, _) => "middleware_error",
                    (_, ToolCallStatus::Failed, _) => "failed",
                    (_, ToolCallStatus::NotFound, _) => "not_found",
                    (_, ToolCallStatus::Completed, true) => "skipped",
                    (_, ToolCallStatus::Completed, false) => "completed",
                };
                trace.finish_step(span, outcome);
            }
            after_tool?;
            result.call_id = call.id.clone();
            result.tool_name = call.name.clone();
            let duration_ms = if skipped {
                0
            } else {
                started.elapsed().as_millis() as u64
            };
            ctx.recorder
                .record(EventMsg::ToolCallEnd(ToolCallEndEvent {
                    result: result.clone(),
                    duration_ms: Some(duration_ms),
                }))
                .await?;
            results.push(result);
        }
        Ok(results)
    }

    /// Runs the standard three-step scheduler and returns its outcome.
    ///
    /// This method does not run turn hooks or record completion events, but
    /// it does run model, tool, and step hooks.
    async fn forward(&mut self, ctx: &mut TurnContext<'_>) -> Result<TurnOutcome, CoreError> {
        let mut step = ctx.initial_step.clone();
        let mut call_usage: Option<TokenUsage> = None;

        loop {
            match step {
                TurnStep::Done {
                    finish,
                    last_agent_message,
                } => {
                    return Ok(TurnOutcome {
                        finish,
                        last_agent_message,
                    });
                }
                TurnStep::CallTool => {
                    let calls = ctx.take_pending_tool_calls()?;
                    let results = self.acting_with_hooks(ctx, calls).await?;
                    let next_iteration = ctx.iteration().checked_add(1);
                    let next = match next_iteration {
                        Some(iteration) if iteration < ctx.config.max_tool_iterations => {
                            TurnStep::CallModel { allow_tools: true }
                        }
                        Some(_) => {
                            ctx.remind(SystemReminder::ToolLimitReached);
                            TurnStep::CallModel { allow_tools: false }
                        }
                        None => TurnStep::Done {
                            finish: FinishReason::ExceedMaxIters,
                            last_agent_message: None,
                        },
                    };
                    let mut next = next;
                    self.schedule_after_step(ctx, StepOutput::Tools(&results), &mut next)
                        .await?;
                    let usage = call_usage.take().ok_or_else(|| {
                        CoreError::Internal("no model usage for the open iteration".into())
                    })?;
                    ctx.finish_model_iteration(usage).await?;
                    ctx.flush_reminders().await?;
                    step = next;
                }
                TurnStep::CallModel { allow_tools } => {
                    if allow_tools && ctx.iteration() >= ctx.config.max_tool_iterations {
                        return Err(CoreError::Internal(
                            "agent enabled tools after the tool iteration budget".into(),
                        ));
                    }
                    let iteration = ctx.begin_model_iteration()?;
                    let ReasoningOutput { response, streamed } =
                        self.reasoning_with_hooks(ctx, allow_tools).await?;
                    call_usage = Some(response.usage);
                    let content = response
                        .content
                        .clone()
                        .or_else(|| streamed.as_ref().map(|message| message.text.clone()));
                    let calls = if allow_tools {
                        response.tool_calls.clone()
                    } else {
                        Vec::new()
                    };
                    let ignored = response.tool_calls.len().saturating_sub(calls.len());
                    if !calls.is_empty() {
                        ctx.set_pending_tool_calls(calls.clone())?;
                    }

                    let default_next = if !calls.is_empty() {
                        TurnStep::CallTool
                    } else {
                        TurnStep::Done {
                            finish: if iteration >= ctx.config.max_tool_iterations {
                                FinishReason::ExceedMaxIters
                            } else {
                                FinishReason::Completed
                            },
                            last_agent_message: content.clone(),
                        }
                    };
                    let mut next = default_next;
                    self.schedule_after_step(ctx, StepOutput::Model(&response), &mut next)
                        .await?;

                    let execute_batch = matches!(next, TurnStep::CallTool);
                    let retained_calls = if execute_batch {
                        calls.clone()
                    } else {
                        if ctx.has_pending_tool_calls() {
                            let _ = ctx.take_pending_tool_calls()?;
                        }
                        Vec::new()
                    };
                    let ignored = ignored + if execute_batch { 0 } else { calls.len() };
                    ctx.record_assistant_message(streamed, content, retained_calls)
                        .await?;
                    if ignored > 0 {
                        ctx.recorder
                            .record(EventMsg::Warning(WarningEvent {
                                message: format!("ignored {ignored} tool call(s)"),
                            }))
                            .await?;
                    }
                    if !execute_batch {
                        let usage = call_usage.take().ok_or_else(|| {
                            CoreError::Internal("no model usage for the open iteration".into())
                        })?;
                        ctx.finish_model_iteration(usage).await?;
                        ctx.flush_reminders().await?;
                    }
                    step = next;
                }
            }
        }
    }

    /// Runs turn hooks around the overridable flow and records completion once.
    async fn forward_with_hooks(&mut self, ctx: &mut TurnContext<'_>) -> Result<(), CoreError> {
        let hook_ctx = ctx.hook_ctx(None);
        for middleware in self.middlewares() {
            middleware
                .before_turn(&hook_ctx, &mut ctx.initial_step)
                .await?;
        }
        ctx.flush_reminders().await?;
        let memory_source = ctx
            .personal_memory_source
            .take()
            .filter(|_| !matches!(ctx.initial_step, TurnStep::Done { .. }));
        if let Some(user) = memory_source {
            let usage = crate::memory::personal_memory::extract(self, ctx, user).await?;
            ctx.usage += usage;
        }
        let outcome = self.forward(ctx).await?;
        for middleware in self.middlewares() {
            middleware.after_turn(&hook_ctx).await?;
        }
        ctx.flush_reminders().await?;
        ctx.recorder
            .record(EventMsg::TokenCount(TokenCountEvent { usage: ctx.usage }))
            .await?;
        ctx.recorder
            .record(EventMsg::TurnComplete(TurnCompleteEvent {
                last_agent_message: outcome.last_agent_message,
                finish_reason: outcome.finish,
            }))
            .await?;
        Ok(())
    }

    async fn schedule_after_step(
        &self,
        ctx: &TurnContext<'_>,
        output: StepOutput<'_>,
        next: &mut TurnStep,
    ) -> Result<(), CoreError> {
        let hook_ctx = ctx.hook_ctx(Some(ctx.iteration()));
        let mut locked_done = match next {
            TurnStep::Done { .. } => Some(next.clone()),
            _ => None,
        };
        for middleware in self.middlewares() {
            middleware.after_step(&hook_ctx, &output, next).await?;
            if let Some(locked) = &locked_done {
                if next != locked {
                    return Err(CoreError::Internal(
                        "middleware attempted to change a locked Done step".into(),
                    ));
                }
            } else if matches!(next, TurnStep::Done { .. }) {
                locked_done = Some(next.clone());
            }
        }
        let next_model_iteration = if ctx.model_iteration_started {
            ctx.iteration().saturating_add(1)
        } else {
            ctx.iteration()
        };
        match next {
            TurnStep::CallTool if !ctx.has_pending_tool_calls() => Err(CoreError::Internal(
                "agent selected CallTool without pending tool calls".into(),
            )),
            TurnStep::CallModel { allow_tools }
                if *allow_tools && next_model_iteration >= ctx.config.max_tool_iterations =>
            {
                Err(CoreError::Internal(
                    "agent enabled tools after the tool iteration budget".into(),
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Creates a fresh per-turn agent from the turn's model, tools, middleware,
/// skills and the session configuration.
pub type AgentFactory = Arc<
    dyn Fn(
            Arc<dyn Llm>,
            Arc<Tools>,
            Vec<Arc<dyn Middleware>>,
            Arc<Skills>,
            &AgentConfig,
        ) -> Box<dyn Agent>
        + Send
        + Sync,
>;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tapestry_protocol::{SessionId, ToolCallId, TurnId};

    use super::*;
    use crate::clock::FixedClock;
    use crate::model::MockLlm;
    use crate::recorder::Recorder;
    use crate::store::InMemoryEventStore;
    use crate::tool::Tools;

    #[test]
    fn context_consumes_initial_plan_and_pending_tool_calls_once() {
        let store = Arc::new(InMemoryEventStore::new());
        let clock = Arc::new(FixedClock::new("2026-11-23", "UTC"));
        let mut recorder = Recorder::new(store, clock, SessionId::new());
        let config = AgentConfig::default();
        let mut ctx = TurnContext::new(&mut recorder, &config, TurnId::new());

        ctx.initial_step = TurnStep::Done {
            finish: FinishReason::Completed,
            last_agent_message: None,
        };
        assert!(matches!(ctx.initial_step, TurnStep::Done { .. }));

        let calls = vec![ToolCall::new(
            ToolCallId::from("a"),
            "echo",
            serde_json::Value::Null,
        )];
        ctx.set_pending_tool_calls(calls.clone()).unwrap();
        assert!(ctx.set_pending_tool_calls(Vec::new()).is_err());
        assert_eq!(ctx.take_pending_tool_calls().unwrap(), calls);
        assert!(ctx.take_pending_tool_calls().is_err());

        let other = TurnContext::new(&mut recorder, &config, TurnId::new());
        assert_eq!(other.iteration(), 0);
        assert_eq!(other.usage(), TokenUsage::default());
        assert!(!other.has_pending_tool_calls());
    }

    #[tokio::test]
    async fn flush_records_queued_reminders_in_order_through_hook_contexts() {
        let store = Arc::new(InMemoryEventStore::new());
        let clock = Arc::new(FixedClock::new("2026-11-23", "UTC"));
        let mut recorder = Recorder::new(store, clock, SessionId::new());
        let config = AgentConfig::default();
        let mut ctx = TurnContext::new(&mut recorder, &config, TurnId::new());

        ctx.remind(SystemReminder::custom("agent"));
        ctx.hook_ctx(None).remind(SystemReminder::custom("hook"));
        let events = ctx.flush_reminders().await.unwrap();

        let texts: Vec<_> = events
            .iter()
            .map(|event| match &event.msg {
                EventMsg::SystemReminder(r) => r.reminder.clone(),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            [
                SystemReminder::custom("agent"),
                SystemReminder::custom("hook")
            ]
        );
        assert!(ctx.flush_reminders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn flush_propagates_event_store_failure() {
        let store = Arc::new(crate::store::testing::FlakyStore::default());
        store.fail_after(0);
        let clock = Arc::new(FixedClock::new("2026-11-23", "UTC"));
        let mut recorder = Recorder::new(store, clock, SessionId::new());
        let config = AgentConfig::default();
        let mut ctx = TurnContext::new(&mut recorder, &config, TurnId::new());

        ctx.remind(SystemReminder::ToolLimitReached);
        assert!(matches!(
            ctx.flush_reminders().await,
            Err(CoreError::EventStore(_))
        ));
    }

    #[tokio::test]
    async fn default_forward_uses_standard_react_schedule() {
        let store = Arc::new(InMemoryEventStore::new());
        let clock = Arc::new(FixedClock::new("2026-11-23", "UTC"));
        let mut recorder = Recorder::new(store, clock, SessionId::new());
        let config = AgentConfig {
            include_time_context: false,
            ..AgentConfig::default()
        };
        let mut agent = crate::agent::ReactAgent::new(
            Arc::new(MockLlm),
            Arc::new(Tools::new()),
            Vec::new(),
            Arc::new(Skills::default()),
        );
        let mut ctx = TurnContext::new(&mut recorder, &config, TurnId::new());
        agent.forward_with_hooks(&mut ctx).await.unwrap();
    }
}
