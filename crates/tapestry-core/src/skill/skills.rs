//! [`Skills`]: the validated skill collection.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;

use super::load_skill_tool::LoadSkillTool;
use super::rules::{normalize_skill_name, validate_skill_description, validate_skill_name};
use super::Skill;
use crate::{CoreError, Tool};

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

    /// A new collection containing only the skills whose name satisfies
    /// `keep`. Used to apply skill filters to the engine's shared pool.
    pub fn filtered(&self, keep: impl Fn(&str) -> bool) -> Self {
        let skills = self
            .skills
            .iter()
            .filter(|(name, _)| keep(name))
            .map(|(name, skill)| (name.clone(), skill.clone()))
            .collect();
        Self { skills }
    }

    /// `load_skill`, ready to register in a [`Tools`](crate::Tools).
    /// `None` when the collection is empty.
    pub fn load_skill_tool(&self) -> Option<Arc<dyn Tool>> {
        if self.skills.is_empty() {
            return None;
        }
        Some(Arc::new(LoadSkillTool::new(self.skills.clone())))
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

#[cfg(test)]
mod tests {
    use super::super::test_support::{MemorySkill, NamedSkill};
    use super::*;

    #[test]
    fn filtered_keeps_only_names_the_predicate_accepts() {
        let skills = Skills::new([
            Arc::new(NamedSkill("a")) as Arc<dyn Skill>,
            Arc::new(NamedSkill("b")),
        ])
        .unwrap();
        let subset = skills.filtered(|name| name == "a");
        assert_eq!(subset.names().collect::<Vec<_>>(), vec!["a"]);
        assert!(!subset.is_empty());

        let empty = skills.filtered(|_| false);
        assert!(empty.is_empty());
        assert!(empty.catalog().is_none());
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
