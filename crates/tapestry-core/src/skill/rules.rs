//! Pure skill naming and description rules shared by every skill source.

use unicode_normalization::UnicodeNormalization;

use crate::CoreError;

pub(super) fn normalize_skill_name(name: &str) -> String {
    name.trim().nfkc().collect()
}

pub(super) fn validate_skill_name(name: &str) -> Result<(), CoreError> {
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

pub(super) fn validate_skill_description(description: &str) -> Result<(), CoreError> {
    if description.trim().is_empty() || description.chars().count() > 1024 {
        return Err(CoreError::InvalidInput(
            "skill description must contain 1–1024 characters".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::test_support::MemorySkill;
    use crate::skill::{Skill, Skills};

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
}
