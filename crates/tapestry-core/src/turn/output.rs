use tapestry_protocol::{MessageId, ModelResponse};

/// Text streamed as deltas for one assistant message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedMessage {
    pub message_id: MessageId,
    pub text: String,
}

/// Result of one reasoning step.
#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningOutput {
    pub response: ModelResponse,
    /// Present when at least one non-empty delta was streamed and recorded.
    pub streamed: Option<StreamedMessage>,
}
