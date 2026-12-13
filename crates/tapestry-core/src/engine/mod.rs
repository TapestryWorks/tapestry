//! Process-level `AgentEngine` resource pool: one shared LLM, tool/skill
//! pool, named agent implementations and middleware, with a hot-swappable
//! [`EngineConfig`] resolved fresh for every turn.
//!
//! The engine is the only turn driver: every session, including the
//! [`crate::TapestrySession::builder`] shortcut, runs its turns through
//! [`AgentEngine`] and the shared `turn::drive_turn` kernel.

mod agent_engine;
mod engine_config;
mod tool_filter;
pub(crate) mod turn;

pub use agent_engine::{
    AgentEngine, AgentEngineBuilder, TurnResources, FRAMEWORK_TOOL_NAMES, REACT_AGENT_KIND,
};
pub use engine_config::{AgentProfile, EngineConfig};
pub use tool_filter::{SkillFilter, ToolFilter};
