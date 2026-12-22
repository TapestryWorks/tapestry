//! Turn-level port for a harness which owns its own model and tool loop.
use crate::{CoreError, Recorder};
use async_trait::async_trait;
use std::collections::HashMap;
use tapestry_protocol::{
    AssistantMessageDeltaEvent, AssistantMessageEvent, AssistantMessageStartEvent, Event, EventMsg,
    ExternalAgentBindingEvent, FinishReason, MessageId, TokenCountEvent, TokenUsage,
    ToolCallBeginEvent, ToolCallEndEvent, TurnAbortReason, TurnAbortedEvent, TurnCompleteEvent,
    TurnStartedEvent, UserMessageEvent, WarningEvent,
};
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub enum ExternalObservation {
    MessageStart(MessageId),
    MessageDelta { id: MessageId, delta: String },
    MessageComplete { id: MessageId, text: String },
    ToolStart(ToolCallBeginEvent),
    ToolComplete(ToolCallEndEvent),
    Warning(String),
}

/// Backend terminal status. An unverified outcome must return an error.
#[derive(Debug)]
pub enum ExternalOutcome {
    Completed { last_message: Option<String> },
    Interrupted,
}

#[async_trait]
pub trait ExternalAgentLoop: Send + Sync {
    /// Stable identity across process restarts, tied to trusted config.
    fn identity(&self) -> &str;
    /// Public label of the configured external model or harness.
    fn model_label(&self) -> &str;
    async fn run(
        &self,
        context: &mut ExternalTurnContext<'_>,
        input: &str,
    ) -> Result<ExternalOutcome, CoreError>;
}

pub struct ExternalTurnContext<'a> {
    recorder: &'a mut Recorder,
    binding: ExternalAgentBindingEvent,
    previous_turn_id: Option<String>,
    cancellation: watch::Receiver<bool>,
    usage: Option<TokenUsage>,
    messages: HashMap<MessageId, bool>,
    tools: HashMap<tapestry_protocol::ToolCallId, (String, bool)>,
}

impl ExternalTurnContext<'_> {
    pub fn thread_id(&self) -> Option<&str> {
        self.binding.thread_id.as_deref()
    }
    pub fn previous_turn_id(&self) -> Option<&str> {
        self.previous_turn_id.as_deref()
    }
    pub fn is_cancelled(&self) -> bool {
        *self.cancellation.borrow()
    }
    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancellation.clone()
    }
    pub fn cumulative_usage(&self) -> Option<TokenUsage> {
        self.binding.cumulative_usage
    }

    /// Persist the external thread before admitting any external turn.
    pub async fn bind_thread(&mut self, thread_id: String) -> Result<(), CoreError> {
        if thread_id.is_empty() || self.thread_id().is_some_and(|s| s != thread_id) {
            return Err(CoreError::InvalidInput(
                "external thread identity changed".into(),
            ));
        }
        self.binding.thread_id = Some(thread_id);
        self.persist().await
    }

    /// Persist the remote turn ID immediately after the start response.
    pub async fn bind_turn(&mut self, id: String) -> Result<(), CoreError> {
        if id.is_empty() || self.thread_id().is_none() || self.binding.external_turn_id.is_some() {
            return Err(CoreError::InvalidInput(
                "invalid external turn binding".into(),
            ));
        }
        self.binding.external_turn_id = Some(id);
        self.persist().await
    }

    /// Report cumulative usage once reliably known. Unknown usage remains
    /// absent instead of inventing a per-turn token count.
    pub async fn report_usage(
        &mut self,
        total: Option<TokenUsage>,
        turn: Option<TokenUsage>,
    ) -> Result<(), CoreError> {
        self.binding.cumulative_usage = total;
        self.usage = turn;
        self.persist().await
    }

    async fn persist(&mut self) -> Result<(), CoreError> {
        self.recorder
            .record(EventMsg::ExternalAgentBinding(self.binding.clone()))
            .await?;
        Ok(())
    }

    pub async fn observe(&mut self, observation: ExternalObservation) -> Result<(), CoreError> {
        if self.binding.external_turn_id.is_none() {
            return Err(CoreError::InvalidInput(
                "external observation before turn binding".into(),
            ));
        }
        let msg = match observation {
            ExternalObservation::MessageStart(message_id) => {
                if self.messages.insert(message_id, false).is_some() {
                    return Err(CoreError::InvalidInput(
                        "duplicate external message start".into(),
                    ));
                }
                EventMsg::AssistantMessageStart(AssistantMessageStartEvent { message_id })
            }
            ExternalObservation::MessageDelta {
                id: message_id,
                delta,
            } => {
                if self.messages.get(&message_id) != Some(&false) {
                    return Err(CoreError::InvalidInput(
                        "external delta without open message".into(),
                    ));
                }
                EventMsg::AssistantMessageDelta(AssistantMessageDeltaEvent { message_id, delta })
            }
            ExternalObservation::MessageComplete {
                id: message_id,
                text,
            } => {
                if self.messages.get(&message_id) != Some(&false) {
                    return Err(CoreError::InvalidInput(
                        "external completion without open message".into(),
                    ));
                }
                self.messages.insert(message_id, true);
                EventMsg::AssistantMessage(AssistantMessageEvent {
                    message_id,
                    content: Some(text),
                    tool_calls: vec![],
                })
            }
            ExternalObservation::ToolStart(ev) => {
                if self
                    .tools
                    .insert(ev.tool_call_id.clone(), (ev.tool_name.clone(), false))
                    .is_some()
                {
                    return Err(CoreError::InvalidInput(
                        "duplicate external tool start".into(),
                    ));
                }
                // The external harness actually requested this action; expose
                // the same canonical tool-call message to AG-UI and projection.
                let message_id = MessageId::new();
                self.recorder
                    .record(EventMsg::AssistantMessageStart(
                        AssistantMessageStartEvent { message_id },
                    ))
                    .await?;
                self.recorder
                    .record(EventMsg::AssistantMessage(AssistantMessageEvent {
                        message_id,
                        content: None,
                        tool_calls: vec![tapestry_protocol::ToolCall::new(
                            ev.tool_call_id.clone(),
                            ev.tool_name.clone(),
                            ev.arguments.clone(),
                        )],
                    }))
                    .await?;
                EventMsg::ToolCallBegin(ev)
            }
            ExternalObservation::ToolComplete(ev) => {
                if self.tools.get(&ev.result.call_id) != Some(&(ev.result.tool_name.clone(), false))
                {
                    return Err(CoreError::InvalidInput(
                        "external tool result does not match an open tool".into(),
                    ));
                }
                self.tools.insert(
                    ev.result.call_id.clone(),
                    (ev.result.tool_name.clone(), true),
                );
                EventMsg::ToolCallEnd(ev)
            }
            ExternalObservation::Warning(message) => EventMsg::Warning(WarningEvent { message }),
        };
        self.recorder.record(msg).await?;
        Ok(())
    }
}

/// Validated under the session lease, before admitting another turn.
pub(crate) fn resolve_binding(
    events: &[Event],
    kind: &str,
    backend: Option<&dyn ExternalAgentLoop>,
) -> Result<Option<ExternalAgentBindingEvent>, CoreError> {
    let previous = events.iter().rev().find_map(|e| match &e.msg {
        EventMsg::ExternalAgentBinding(b) => Some(b.clone()),
        _ => None,
    });
    match (previous, backend) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(CoreError::InvalidInput(
            "external session cannot switch to an internal agent loop".into(),
        )),
        (None, Some(backend)) => {
            if events
                .iter()
                .any(|e| matches!(e.msg, EventMsg::TurnStarted(_)))
            {
                return Err(CoreError::InvalidInput(
                    "existing internal session cannot switch to an external agent loop".into(),
                ));
            }
            Ok(Some(ExternalAgentBindingEvent {
                kind: kind.to_owned(),
                backend_id: backend.identity().to_owned(),
                thread_id: None,
                external_turn_id: None,
                cumulative_usage: Some(TokenUsage::default()),
            }))
        }
        (Some(mut binding), Some(backend)) => {
            if binding.kind != kind || binding.backend_id != backend.identity() {
                return Err(CoreError::InvalidInput(
                    "external session cannot switch backend identity".into(),
                ));
            }
            // Only verified terminal outcomes permit another external submission.
            let last_turn = events
                .iter()
                .rev()
                .find(|e| matches!(e.msg, EventMsg::TurnStarted(_)))
                .and_then(|e| e.turn_id);
            // A reservation written before the first TurnStarted cannot
            // have caused a remote action. It can safely be resumed, but
            // still prevents switching backend kind or identity.
            if last_turn.is_none()
                && binding.thread_id.is_none()
                && binding.external_turn_id.is_none()
            {
                return Ok(Some(binding));
            }
            if !last_turn.is_some_and(|id| {
                events.iter().any(|e| {
                    e.turn_id == Some(id)
                        && matches!(e.msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
                })
            }) {
                return Err(CoreError::InvalidInput("previous external turn outcome is uncertain; reconcile before starting a new session".into()));
            }
            binding.external_turn_id = events.iter().rev().find_map(|event| match &event.msg {
                EventMsg::ExternalAgentBinding(b) => b.external_turn_id.clone(),
                _ => None,
            });
            Ok(Some(binding))
        }
    }
}

pub(crate) async fn drive(
    recorder: &mut Recorder,
    backend: &dyn ExternalAgentLoop,
    binding: ExternalAgentBindingEvent,
    input: String,
    name: Option<String>,
    cancellation: watch::Receiver<bool>,
) -> Result<(), CoreError> {
    recorder
        .record(EventMsg::TurnStarted(TurnStartedEvent {}))
        .await?;
    recorder
        .record(EventMsg::UserMessage(UserMessageEvent {
            name,
            content: input.clone(),
        }))
        .await?;
    let mut binding = binding;
    let previous_turn_id = binding.external_turn_id.take();
    let mut context = ExternalTurnContext {
        recorder,
        binding,
        previous_turn_id,
        cancellation,
        usage: None,
        messages: HashMap::new(),
        tools: HashMap::new(),
    };
    context.persist().await?;
    let outcome = if context.is_cancelled() {
        ExternalOutcome::Interrupted
    } else {
        backend.run(&mut context, &input).await?
    };
    if let Some(usage) = context.usage {
        context
            .recorder
            .record(EventMsg::TokenCount(TokenCountEvent { usage }))
            .await?;
    }
    let terminal = match outcome {
        ExternalOutcome::Completed { last_message } => {
            if context.messages.values().any(|done| !*done)
                || context.tools.values().any(|(_, done)| !*done)
            {
                return Err(CoreError::Internal(
                    "external success with unverified open items".into(),
                ));
            }
            if context.binding.external_turn_id.is_none() {
                return Err(CoreError::Internal(
                    "external success without a remote turn identity".into(),
                ));
            }
            EventMsg::TurnComplete(TurnCompleteEvent {
                last_agent_message: last_message,
                finish_reason: FinishReason::Completed,
            })
        }
        ExternalOutcome::Interrupted => EventMsg::TurnAborted(TurnAbortedEvent {
            reason: TurnAbortReason::Interrupted,
            message: None,
        }),
    };
    context.recorder.record(terminal).await?;
    Ok(())
}
