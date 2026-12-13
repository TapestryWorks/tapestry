//! Agent Skills: the `Skill` extension point, the `SKILL.md` file
//! implementation, the validated `Skills` collection and the `load_skill` tool.

mod file_skill;
mod load_skill_tool;
mod rules;
mod skill_trait;
mod skills;
#[cfg(test)]
mod test_support;

pub use file_skill::FileSkill;
pub use load_skill_tool::LOAD_SKILL_TOOL_NAME;
pub use skill_trait::Skill;
pub use skills::Skills;
