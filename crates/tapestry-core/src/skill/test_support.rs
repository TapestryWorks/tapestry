//! Shared fixtures for skill tests.

use std::fs;
use std::path::{Path, PathBuf};

use super::Skill;

pub(super) struct NamedSkill(pub(super) &'static str);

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

pub(super) fn write_skill(root: &Path, name: &str, content: &str) -> PathBuf {
    let directory = root.join(name);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("SKILL.md"), content).unwrap();
    directory
}

pub(super) struct MemorySkill {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) content: String,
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
