//! The `load_skill` framework tool.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};

use super::rules::normalize_skill_name;
use super::Skill;
use crate::Tool;

pub const LOAD_SKILL_TOOL_NAME: &str = "load_skill";

pub(super) struct LoadSkillTool {
    skills: BTreeMap<String, Arc<dyn Skill>>,
}

impl LoadSkillTool {
    pub(super) fn new(skills: BTreeMap<String, Arc<dyn Skill>>) -> Self {
        Self { skills }
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> &str {
        LOAD_SKILL_TOOL_NAME
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().into(),
            description: "Load instructions for an applicable skill by name before using it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "enum": self.skills.keys().collect::<Vec<_>>()}
                },
                "required": ["name"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let Some(name) = call.arguments.get("name").and_then(Value::as_str) else {
            return ToolResult::failed(call, "expected a skill name");
        };
        let Some(skill) = self.skills.get(&normalize_skill_name(name)) else {
            return ToolResult::failed(call, "unknown skill name");
        };
        ToolResult::completed(call, skill.content())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tapestry_protocol::{ToolCallId, ToolCallStatus};
    use tempfile::TempDir;

    use super::super::test_support::{write_skill, MemorySkill};
    use super::*;
    use crate::skill::{FileSkill, Skills};

    #[tokio::test]
    async fn memory_and_file_skills_behave_identically() {
        let root = TempDir::new().unwrap();
        let directory = write_skill(
            root.path(),
            "code-review",
            "---\nname: code-review\ndescription: Review code changes\n---\nCheck the edge cases.",
        );
        let file_skill: Arc<dyn Skill> = Arc::new(FileSkill::read(&directory).unwrap());
        let memory_skill: Arc<dyn Skill> = Arc::new(MemorySkill {
            name: "summarize".into(),
            description: "Review code changes".into(),
            content: format!(
                "Skill directory: {}\n\nCheck the edge cases.",
                directory.display()
            ),
        });

        let skills = Skills::new([file_skill, memory_skill]).unwrap();
        let catalog = skills.catalog().unwrap();
        assert!(catalog.contains("code-review"));
        assert!(catalog.contains("summarize"));
        assert!(!catalog.contains("Check the edge cases."));

        let tool = skills.load_skill_tool().unwrap();
        let call = |name: &str| {
            ToolCall::new(
                ToolCallId::generate(),
                LOAD_SKILL_TOOL_NAME,
                json!({"name": name}),
            )
        };
        let file_result = tool.execute(&call("code-review")).await;
        let memory_result = tool.execute(&call("summarize")).await;
        assert_eq!(file_result.status, ToolCallStatus::Completed);
        assert_eq!(memory_result.status, ToolCallStatus::Completed);
        assert_eq!(file_result.output, memory_result.output);
    }

    #[tokio::test]
    async fn advertises_metadata_and_returns_only_the_requested_instructions() {
        let root = TempDir::new().unwrap();
        let review = write_skill(
            root.path(),
            "code-review",
            "\u{feff}---\r\nname: code-review\r\ndescription: Review code changes\r\nlicense: MIT\r\n---\r\nCheck the edge cases.\r\n",
        );
        let summary = write_skill(
            root.path(),
            "summarize",
            "---\nname: summarize\ndescription: Summarize documents\n---\nWrite a short summary.",
        );
        let skills: Vec<Arc<dyn Skill>> = vec![
            Arc::new(FileSkill::read(&summary).unwrap()),
            Arc::new(FileSkill::read(&review).unwrap()),
        ];
        let skills = Skills::new(skills).unwrap();

        let catalog = skills.catalog().unwrap();
        assert!(catalog.contains("Review code changes"));
        assert!(!catalog.contains("Check the edge cases."));

        let tool = skills.load_skill_tool().unwrap();
        assert_eq!(
            tool.spec().parameters["properties"]["name"]["enum"],
            json!(["code-review", "summarize"])
        );
        fs::remove_file(review.join("SKILL.md")).unwrap();
        let call =
            |arguments| ToolCall::new(ToolCallId::generate(), LOAD_SKILL_TOOL_NAME, arguments);
        let result = tool.execute(&call(json!({"name": "code-review"}))).await;
        assert_eq!(result.status, ToolCallStatus::Completed);
        assert_eq!(
            result.output,
            format!(
                "Skill directory: {}\n\nCheck the edge cases.\r\n",
                review.display()
            )
        );
        for arguments in [json!({}), json!({"name": "../code-review"})] {
            let result = tool.execute(&call(arguments)).await;
            assert_eq!(result.status, ToolCallStatus::Failed);
        }
    }

    #[tokio::test]
    async fn registers_and_loads_normalized_unicode_names() {
        let root = TempDir::new().unwrap();
        let name = "审".repeat(64);
        let long = write_skill(
            root.path(),
            &name,
            &format!("---\nname: {name}\ndescription: Review code\n---\nCheck the diff."),
        );
        let normalized = write_skill(
            root.path(),
            "代码审查-２",
            "---\nname: 代码审查-２\ndescription: Review code\n---\nCheck the diff.",
        );
        let skills: Vec<Arc<dyn Skill>> = vec![
            Arc::new(FileSkill::read(&long).unwrap()),
            Arc::new(FileSkill::read(&normalized).unwrap()),
        ];
        let skills = Skills::new(skills).unwrap();
        let tool = skills.load_skill_tool().unwrap();
        assert_eq!(
            tool.spec().parameters["properties"]["name"]["enum"],
            json!(["代码审查-2", name])
        );

        let result = tool
            .execute(&ToolCall::new(
                ToolCallId::generate(),
                LOAD_SKILL_TOOL_NAME,
                json!({"name": "代码审查-２"}),
            ))
            .await;
        assert_eq!(result.status, ToolCallStatus::Completed);
        assert!(result.output.ends_with("Check the diff."));
    }
}
