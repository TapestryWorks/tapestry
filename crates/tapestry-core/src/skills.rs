//! Agent Skills loaded from explicitly configured local directories.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};

use crate::{CoreError, Tool, ToolRegistry};

pub const LOAD_SKILL_TOOL_NAME: &str = "load_skill";

#[derive(Deserialize)]
struct SkillMetadata {
    name: String,
    description: String,
}

struct Skill {
    metadata: SkillMetadata,
    directory: PathBuf,
    instructions: String,
}

impl Skill {
    fn read(directory: &Path) -> Result<Self, CoreError> {
        let directory = std::path::absolute(directory).map_err(|error| {
            CoreError::InvalidInput(format!("{}: {error}", directory.display()))
        })?;
        let path = directory.join("SKILL.md");
        let invalid =
            |message: &str| CoreError::InvalidInput(format!("{}: {message}", path.display()));

        let file = fs::metadata(&path).map_err(|error| invalid(&error.to_string()))?;
        if !file.is_file() {
            return Err(invalid("expected a regular file"));
        }
        let source = fs::read_to_string(&path).map_err(|error| invalid(&error.to_string()))?;
        let (frontmatter, instructions) =
            split_frontmatter(&source).ok_or_else(|| invalid("expected YAML frontmatter"))?;
        let metadata: SkillMetadata = serde_yaml_ng::from_str(frontmatter)
            .map_err(|error| invalid(&format!("invalid skill frontmatter: {error}")))?;

        let name = &metadata.name;
        if name.is_empty()
            || name.len() > 64
            || name.starts_with('-')
            || name.ends_with('-')
            || name.contains("--")
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(invalid("invalid skill name"));
        }
        if directory.file_name().and_then(|name| name.to_str()) != Some(name.as_str()) {
            return Err(invalid("skill name must match the directory name"));
        }
        if metadata.description.trim().is_empty() || metadata.description.chars().count() > 1024 {
            return Err(invalid("skill description must contain 1–1024 characters"));
        }

        Ok(Self {
            metadata,
            directory,
            instructions: instructions.to_owned(),
        })
    }
}

fn split_frontmatter(source: &str) -> Option<(&str, &str)> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let rest = source
        .strip_prefix("---\r\n")
        .or_else(|| source.strip_prefix("---\n"))?;
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((&rest[..end], &rest[end + line.len()..]));
        }
        end += line.len();
    }
    None
}

struct LoadSkillTool {
    skills: BTreeMap<String, Skill>,
}

impl ToolRegistry {
    /// Read and validate `SKILL.md` in each supplied directory, then register
    /// `load_skill` as a single tool. An empty list registers nothing.
    ///
    /// The catalog and Markdown instructions are snapshotted at registration.
    /// Model requests see the catalog, and only a tool call by name returns
    /// instructions. All directories must validate before the registry changes.
    pub fn register_skills(
        &mut self,
        directories: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<(), CoreError> {
        let mut directories = directories.into_iter().peekable();
        if directories.peek().is_none() {
            return Ok(());
        }
        if self.get(LOAD_SKILL_TOOL_NAME).is_some() {
            return Err(CoreError::Tool(format!(
                "tool `{LOAD_SKILL_TOOL_NAME}` is already registered"
            )));
        }

        let mut skills = BTreeMap::new();
        for directory in directories {
            let skill = Skill::read(directory.as_ref())?;
            let name = skill.metadata.name.clone();
            if skills.insert(name.clone(), skill).is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "duplicate skill name `{name}`"
                )));
            }
        }
        self.register(Arc::new(LoadSkillTool { skills }));
        Ok(())
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> &str {
        LOAD_SKILL_TOOL_NAME
    }

    fn spec(&self) -> ToolSpec {
        let mut description = String::from(
            "Load instructions for an applicable skill by name before using it. Available skills:",
        );
        for skill in self.skills.values() {
            description.push_str(&format!(
                "\n- {}: {}",
                skill.metadata.name,
                skill.metadata.description.trim()
            ));
        }
        ToolSpec {
            name: self.name().into(),
            description,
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
        let Some(skill) = self.skills.get(name) else {
            return ToolResult::failed(call, "unknown skill name");
        };

        ToolResult::completed(
            call,
            format!(
                "Skill directory: {}\n\n{}",
                skill.directory.display(),
                skill.instructions
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use tapestry_protocol::{ToolCallId, ToolCallStatus};
    use tempfile::TempDir;

    use super::*;

    fn write_skill(root: &Path, name: &str, content: &str) -> PathBuf {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("SKILL.md"), content).unwrap();
        directory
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
        let mut registry = ToolRegistry::new();
        registry.register_skills([summary, review.clone()]).unwrap();

        let specs = registry.specs();
        assert_eq!(specs.len(), 1);
        assert!(specs[0]
            .description
            .contains("code-review: Review code changes"));
        assert!(!specs[0].description.contains("Check the edge cases."));
        assert_eq!(
            specs[0].parameters["properties"]["name"]["enum"],
            json!(["code-review", "summarize"])
        );

        let tool = registry.get(LOAD_SKILL_TOOL_NAME).unwrap();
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

    #[test]
    fn registration_is_atomic_when_a_skill_is_invalid_or_duplicated() {
        let root = TempDir::new().unwrap();
        let valid = write_skill(
            root.path(),
            "review",
            "---\nname: review\ndescription: Review code\n---\nCheck the diff.",
        );
        let mut registry = ToolRegistry::new();
        registry.register_skills(Vec::<PathBuf>::new()).unwrap();
        assert!(registry.specs().is_empty());

        for content in [
            "# Missing frontmatter",
            "---\nname: broken\ndescription: [invalid\n---\nInstructions.",
            "---\nname: different\ndescription: Wrong folder\n---\nInstructions.",
            "---\nname: broken\ndescription: ' '\n---\nInstructions.",
        ] {
            let broken = write_skill(root.path(), "broken", content);
            let error = registry.register_skills([&valid, &broken]).unwrap_err();
            assert!(error.to_string().contains("SKILL.md"));
            assert!(registry.specs().is_empty());
        }

        let error = registry.register_skills([&valid, &valid]).unwrap_err();
        assert!(error.to_string().contains("duplicate skill name"));
        assert!(registry.specs().is_empty());

        registry.register_skills([&valid]).unwrap();
        let error = registry.register_skills([&valid]).unwrap_err();
        assert!(error.to_string().contains("already registered"));
        assert_eq!(registry.specs().len(), 1);
    }
}
