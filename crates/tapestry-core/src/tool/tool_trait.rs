use async_trait::async_trait;
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn spec(&self) -> ToolSpec;

    /// Whether the registry should add Tapestry's call-description argument.
    /// Return false when the tool's input schema must be passed through intact.
    fn requires_call_description(&self) -> bool {
        true
    }

    /// Always returns a result; failures must not be surfaced as errors.
    /// Build it with `ToolResult::completed/failed(call, ..)`; the agent loop
    /// overwrites `call_id` and `tool_name` with those of `call`.
    async fn execute(&self, call: &ToolCall) -> ToolResult;
}
