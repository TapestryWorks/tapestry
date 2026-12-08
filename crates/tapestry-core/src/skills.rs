//! Agent Skills: a `Skill` extension point plus the collection that validates
//! names and descriptions, builds the model-facing catalog and the
//! `load_skill` tool.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};
use unicode_normalization::UnicodeNormalization;

use crate::{CoreError, Tool};

pub const LOAD_SKILL_TOOL_NAME: &str = "load_skill";
const MAX_SKILL_FILE_BYTES: usize = 1024 * 1024;

/// A unit of instructions the model can load by name before using it.
///
/// Synchronous and snapshot-based: implementations capture their content at
/// construction time. [`FileSkill`] reads from a local `SKILL.md`; callers can
/// also implement this trait directly for in-memory skills.
pub trait Skill: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// The text returned by `load_skill` when this skill is requested.
    fn content(&self) -> String;
}

#[derive(Deserialize)]
struct SkillMetadata {
    name: String,
    description: String,
}

/// A skill backed by a local directory's `SKILL.md`.
#[derive(Debug)]
pub struct FileSkill {
    name: String,
    description: String,
    directory: PathBuf,
    instructions: String,
}

impl FileSkill {
    /// Read and snapshot `SKILL.md` in `directory`.
    ///
    /// The file must be a regular UTF-8 file of at most 1 MiB, with YAML
    /// frontmatter (a leading BOM and CRLF line endings are tolerated). The
    /// frontmatter name, after trimming and NFKC normalization, must match the
    /// directory name under NFKC. Name format and description length are
    /// validated later by [`Skills`], not here.
    pub fn read(directory: impl AsRef<Path>) -> Result<Self, CoreError> {
        let directory = directory.as_ref();
        let directory = std::path::absolute(directory).map_err(|error| {
            CoreError::InvalidInput(format!("{}: {error}", directory.display()))
        })?;
        let path = directory.join("SKILL.md");
        let invalid =
            |message: &str| CoreError::InvalidInput(format!("{}: {message}", path.display()));

        let metadata = fs::metadata(&path).map_err(|error| invalid(&error.to_string()))?;
        if !metadata.is_file() {
            return Err(invalid("expected a regular file"));
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        // Avoid blocking if the path becomes a FIFO between the check and open.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options
            .open(&path)
            .map_err(|error| invalid(&error.to_string()))?;
        let metadata = file
            .metadata()
            .map_err(|error| invalid(&error.to_string()))?;
        if !metadata.is_file() {
            return Err(invalid("expected a regular file"));
        }
        let too_large = || invalid("SKILL.md exceeds the 1 MiB read limit");
        if metadata.len() > MAX_SKILL_FILE_BYTES as u64 {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        file.take((MAX_SKILL_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| invalid(&error.to_string()))?;
        if bytes.len() > MAX_SKILL_FILE_BYTES {
            return Err(too_large());
        }
        let source = String::from_utf8(bytes).map_err(|error| invalid(&error.to_string()))?;
        let (frontmatter, instructions) =
            split_frontmatter(&source).ok_or_else(|| invalid("expected YAML frontmatter"))?;
        let mut metadata: SkillMetadata = serde_yaml_ng::from_str(frontmatter)
            .map_err(|error| invalid(&format!("invalid skill frontmatter: {error}")))?;

        metadata.name = normalize_skill_name(&metadata.name);
        let directory_name = directory.file_name().and_then(|name| name.to_str());
        if !directory_name
            .is_some_and(|directory_name| directory_name.nfkc().eq(metadata.name.chars()))
        {
            return Err(invalid("skill name must match the directory name"));
        }

        Ok(Self {
            name: metadata.name,
            description: metadata.description,
            directory,
            instructions: instructions.to_owned(),
        })
    }
}

impl Skill for FileSkill {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn content(&self) -> String {
        format!(
            "Skill directory: {}\n\n{}",
            self.directory.display(),
            self.instructions
        )
    }
}

fn normalize_skill_name(name: &str) -> String {
    name.trim().nfkc().collect()
}

fn validate_skill_name(name: &str) -> Result<(), CoreError> {
    let valid = !name.is_empty()
        && name.chars().count() <= 64
        && name.chars().eq(name.to_lowercase().chars())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '-');
    if valid {
        Ok(())
    } else {
        Err(CoreError::InvalidInput(format!(
            "invalid skill name `{name}`"
        )))
    }
}

fn validate_skill_description(description: &str) -> Result<(), CoreError> {
    if description.trim().is_empty() || description.chars().count() > 1024 {
        return Err(CoreError::InvalidInput(
            "skill description must contain 1–1024 characters".into(),
        ));
    }
    Ok(())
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

/// Validated collection of skills shared by one agent.
///
/// Names and descriptions are validated uniformly for every skill source,
/// whether read from a directory or supplied in memory. Registration is
/// atomic: any invalid or duplicate skill fails the whole collection.
#[derive(Default)]
pub struct Skills {
    skills: BTreeMap<String, Arc<dyn Skill>>,
}

impl std::fmt::Debug for Skills {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Skills")
            .field("names", &self.skills.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Skills {
    pub fn new(skills: impl IntoIterator<Item = Arc<dyn Skill>>) -> Result<Self, CoreError> {
        let mut validated = BTreeMap::new();
        for skill in skills {
            let name = normalize_skill_name(skill.name());
            validate_skill_name(&name)?;
            validate_skill_description(skill.description())?;
            if validated.insert(name.clone(), skill).is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "duplicate skill name `{name}`"
                )));
            }
        }
        Ok(Self { skills: validated })
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Names of every skill in this collection, in sorted order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.skills.keys().map(String::as_str)
    }

    /// A new collection containing only the already-validated skills named in
    /// `names` (silently ignoring any that aren't present). Used to build an
    /// agent profile's skill subset from the engine's shared pool.
    pub fn subset(&self, names: &[String]) -> Self {
        let skills = names
            .iter()
            .filter_map(|name| {
                let normalized = normalize_skill_name(name);
                self.skills
                    .get(&normalized)
                    .map(|skill| (normalized, skill.clone()))
            })
            .collect();
        Self { skills }
    }

    /// `load_skill`, ready to register in a [`ToolRegistry`](crate::ToolRegistry).
    /// `None` when the collection is empty.
    pub fn load_skill_tool(&self) -> Option<Arc<dyn Tool>> {
        if self.skills.is_empty() {
            return None;
        }
        Some(Arc::new(LoadSkillTool {
            skills: self.skills.clone(),
        }))
    }

    /// System-prompt text listing each skill's name and description.
    /// `None` when the collection is empty.
    pub fn catalog(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let metadata: Vec<_> = self
            .skills
            .iter()
            .map(|(name, skill)| json!({"name": name, "description": skill.description()}))
            .collect();
        Some(format!(
            "Available skills (name and description). Call load_skill by name before using an applicable skill.\n{}",
            json!(metadata)
        ))
    }
}

struct LoadSkillTool {
    skills: BTreeMap<String, Arc<dyn Skill>>,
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
    use tapestry_protocol::{ToolCallId, ToolCallStatus};
    use tempfile::TempDir;

    use super::*;

    struct NamedSkill(&'static str);

    impl Skill for NamedSkill {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "A named skill"
        }
        fn content(&self) -> String {
            format!("{} content", self.0)
        }
    }

    #[test]
    fn subset_selects_only_the_requested_names_and_ignores_unknown_ones() {
        let skills = Skills::new([
            Arc::new(NamedSkill("a")) as Arc<dyn Skill>,
            Arc::new(NamedSkill("b")),
        ])
        .unwrap();
        let subset = skills.subset(&["a".to_owned(), "missing".to_owned()]);
        assert_eq!(subset.names().collect::<Vec<_>>(), vec!["a"]);
        assert!(!subset.is_empty());

        let empty = skills.subset(&[]);
        assert!(empty.is_empty());
        assert!(empty.catalog().is_none());
    }

    fn write_skill(root: &Path, name: &str, content: &str) -> PathBuf {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("SKILL.md"), content).unwrap();
        directory
    }

    struct MemorySkill {
        name: String,
        description: String,
        content: String,
    }

    impl Skill for MemorySkill {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            &self.description
        }
        fn content(&self) -> String {
            self.content.clone()
        }
    }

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

    #[test]
    fn enforces_skill_file_size_limit_at_read() {
        let root = TempDir::new().unwrap();
        let header = "---\nname: review\ndescription: Review code\n---\n";
        let mut content = format!(
            "{header}{}",
            "a".repeat(MAX_SKILL_FILE_BYTES - header.len())
        );
        let directory = write_skill(root.path(), "review", &content);
        FileSkill::read(&directory).unwrap();

        content.push('a');
        fs::write(directory.join("SKILL.md"), content).unwrap();
        let error = FileSkill::read(&directory).unwrap_err();
        assert!(error.to_string().contains("exceeds the 1 MiB read limit"));
    }

    #[test]
    fn file_skill_read_rejects_malformed_or_mismatched_files() {
        let root = TempDir::new().unwrap();
        for content in [
            "# Missing frontmatter",
            "---\nname: broken\ndescription: [invalid\n---\nInstructions.",
            "---\nname: different\ndescription: Wrong folder\n---\nInstructions.",
        ] {
            let broken = write_skill(root.path(), "broken", content);
            let error = FileSkill::read(&broken).unwrap_err();
            assert!(error.to_string().contains("SKILL.md"));
        }
    }

    #[test]
    fn skills_collection_rejects_invalid_names_and_descriptions() {
        for (name, description) in [
            ("Code_Review", "Review code"),
            ("-review", "Review code"),
            ("review-", "Review code"),
            ("re--view", "Review code"),
            ("review", "   "),
            ("review", ""),
        ] {
            let skill: Arc<dyn Skill> = Arc::new(MemorySkill {
                name: name.into(),
                description: description.into(),
                content: "content".into(),
            });
            assert!(Skills::new([skill]).is_err());
        }
    }

    #[test]
    fn skills_collection_is_atomic_when_a_skill_is_invalid_or_duplicated() {
        let valid: Arc<dyn Skill> = Arc::new(MemorySkill {
            name: "review".into(),
            description: "Review code".into(),
            content: "content".into(),
        });
        let empty: [Arc<dyn Skill>; 0] = [];
        assert!(Skills::new(empty).unwrap().is_empty());

        let invalid: Arc<dyn Skill> = Arc::new(MemorySkill {
            name: "Broken".into(),
            description: "Review code".into(),
            content: "content".into(),
        });
        let error = Skills::new([valid.clone(), invalid]).unwrap_err();
        assert!(error.to_string().contains("invalid skill name"));

        let duplicate: Arc<dyn Skill> = Arc::new(MemorySkill {
            name: "review".into(),
            description: "Review code again".into(),
            content: "content".into(),
        });
        let error = Skills::new([valid.clone(), duplicate]).unwrap_err();
        assert!(error.to_string().contains("duplicate skill name"));

        let skills = Skills::new([valid]).unwrap();
        assert!(!skills.is_empty());
    }
}
