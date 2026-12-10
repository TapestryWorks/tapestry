//! Process-level `AgentEngine` resource pool: one shared LLM, tool/skill
//! pool, named agent implementations and middleware, with a hot-swappable
//! [`EngineConfig`] resolved fresh for every turn.
//!
//! This is additive: [`crate::AgentLoop`] and [`crate::ThreadBuilder`] keep
//! working exactly as before. [`AgentEngine::thread_builder`] gives threads
//! an alternative, engine-backed path.

mod agent_engine;
mod engine_config;
mod tool_filter;

pub use agent_engine::{
    AgentEngine, AgentEngineBuilder, TurnResources, FRAMEWORK_TOOL_NAMES, REACT_AGENT_KIND,
};
pub use engine_config::{AgentProfile, EngineConfig};
pub use tool_filter::{SkillFilter, ToolFilter};
