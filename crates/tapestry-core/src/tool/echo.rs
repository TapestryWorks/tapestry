use async_trait::async_trait;
use serde_json::Value;
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};

use super::Tool;

/// Simple echo tool for mock demonstrations.
pub struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo".into(),
            description: "Echo the given input back.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"input": {"type": "string"}},
                "required": ["input"],
            }),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let input = call
            .arguments
            .get("input")
            .and_then(Value::as_str)
            .unwrap_or("");
        ToolResult::completed(call, input)
    }
}

#[cfg(test)]
mod tests {
    use tapestry_protocol::{ToolCallId, ToolCallStatus};

    use super::*;

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall::new(ToolCallId::generate(), name, arguments)
    }

    #[tokio::test]
    async fn echo_tool_returns_input() {
        let call = call("echo", serde_json::json!({"input": "ping"}));
        let result = EchoTool.execute(&call).await;
        assert_eq!(result.output, "ping");
        assert_eq!(result.status, ToolCallStatus::Completed);
        assert_eq!(result.call_id, call.id);
        assert_eq!(result.tool_name, "echo");
    }

    #[test]
    fn echo_spec_describes_input() {
        let spec = EchoTool.spec();
        assert_eq!(spec.name, "echo");
        assert_eq!(spec.parameters["properties"]["input"]["type"], "string");
    }
}
