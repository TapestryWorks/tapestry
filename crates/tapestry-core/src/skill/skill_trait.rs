//! The `Skill` extension point.

/// A unit of instructions the model can load by name before using it.
///
/// Synchronous and snapshot-based: implementations capture their content at
/// construction time. [`FileSkill`](super::FileSkill) reads from a local `SKILL.md`; callers can
/// also implement this trait directly for in-memory skills.
pub trait Skill: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// The text returned by `load_skill` when this skill is requested.
    fn content(&self) -> String;
}
