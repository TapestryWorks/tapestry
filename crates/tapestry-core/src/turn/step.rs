use tapestry_protocol::{FinishReason, ModelResponse, ToolResult};

/// What the turn driver should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStep {
    CallModel {
        allow_tools: bool,
    },
    /// Execute the pending tool calls stored in [`TurnContext`].
    CallTool,
    Done {
        finish: FinishReason,
        last_agent_message: Option<String>,
    },
}

/// Result produced by a successful model step or by executing the pending tool calls.
#[derive(Debug, Clone, PartialEq)]
pub enum StepOutput<'a> {
    Model(&'a ModelResponse),
    Tools(&'a [ToolResult]),
}

/// Successful outcome of one turn, before completion events are recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub finish: FinishReason,
    pub last_agent_message: Option<String>,
}
