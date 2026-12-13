use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tapestry_protocol::ToolSpec;

use super::Tool;

/// Name-keyed set of tools available to the agent loop.
#[derive(Clone, Default)]
pub struct Tools {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl Tools {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_owned(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Specs of all registered tools, sorted by name for deterministic requests.
    /// By default, schemas are extended with a required `description`
    /// argument that states why the model is calling the tool. Tools can opt
    /// out to preserve their declared schema.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .values()
            .map(|tool| {
                let mut spec = tool.spec();
                if tool.requires_call_description() {
                    require_call_description(&mut spec.parameters);
                }
                spec
            })
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }
}

/// Adds a required string `description` property to an object schema.
/// A tool-defined `description` property is kept; non-object schemas are untouched.
fn require_call_description(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    let properties = obj
        .entry("properties")
        .or_insert_with(|| Value::Object(Default::default()));
    if let Some(properties) = properties.as_object_mut() {
        properties.entry("description").or_insert_with(|| {
            serde_json::json!({
                "type": "string",
                "description": "Why this tool is being called.",
            })
        });
    }
    let required = obj
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(required) = required.as_array_mut() {
        if !required.iter().any(|v| v == "description") {
            required.push(Value::String("description".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use tapestry_protocol::{ToolCall, ToolCallId, ToolCallStatus, ToolResult};

    use super::*;
    use crate::tool::EchoTool;

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall::new(ToolCallId::generate(), name, arguments)
    }

    struct NamedTool(&'static str);

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, call: &ToolCall) -> ToolResult {
            ToolResult::failed(call, "boom")
        }
    }

    #[tokio::test]
    async fn failure_is_a_result_not_an_error() {
        let result = NamedTool("x").execute(&call("x", Value::Null)).await;
        assert_eq!(result.status, ToolCallStatus::Failed);
        assert_eq!(result.output, "boom");
    }

    #[test]
    fn registry_lookup() {
        let mut registry = Tools::new();
        registry.register(Arc::new(EchoTool));
        assert!(registry.get("echo").is_some());
        assert!(registry.get("missing").is_none());
    }

    #[test]
    fn registry_specs_require_description() {
        let mut registry = Tools::new();
        registry.register(Arc::new(EchoTool));
        registry.register(Arc::new(NamedTool("bare")));
        for spec in registry.specs() {
            assert_eq!(
                spec.parameters["properties"]["description"]["type"],
                "string"
            );
            let required = spec.parameters["required"].as_array().unwrap();
            assert_eq!(required.iter().filter(|v| *v == "description").count(), 1);
        }
        let echo = registry
            .specs()
            .into_iter()
            .find(|s| s.name == "echo")
            .unwrap();
        assert_eq!(
            echo.parameters["required"],
            serde_json::json!(["input", "description"])
        );
        // The tool's own spec is unchanged.
        assert!(EchoTool.spec().parameters["properties"]
            .get("description")
            .is_none());
    }

    #[test]
    fn require_description_skips_non_object_and_keeps_custom() {
        let mut schema = serde_json::json!(true);
        require_call_description(&mut schema);
        assert_eq!(schema, serde_json::json!(true));

        let mut schema = serde_json::json!({
            "type": "object",
            "properties": {"description": {"type": "string", "description": "custom"}},
            "required": ["description"],
        });
        require_call_description(&mut schema);
        assert_eq!(schema["properties"]["description"]["description"], "custom");
        assert_eq!(schema["required"], serde_json::json!(["description"]));
    }

    #[test]
    fn registry_specs_are_sorted() {
        let mut registry = Tools::new();
        registry.register(Arc::new(NamedTool("zeta")));
        registry.register(Arc::new(EchoTool));
        let names: Vec<_> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["echo", "zeta"]);
    }
}
