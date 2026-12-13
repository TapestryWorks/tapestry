//! [`FileSkill`]: a skill read from a local `SKILL.md`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use super::rules::normalize_skill_name;
use super::Skill;
use crate::CoreError;

const MAX_SKILL_FILE_BYTES: usize = 1024 * 1024;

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

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::super::test_support::write_skill;
    use super::*;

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
}
