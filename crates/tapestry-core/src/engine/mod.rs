//! Process-level `AgentEngine` resource pool: one shared LLM, tool/skill
//! pool, named agent implementations and middleware, with a hot-swappable
//! [`EngineConfig`] resolved fresh for every turn.
//!
//! The engine resolves per-turn resources; turn execution lives in
//! [`crate::turn`].

mod agent_engine;
mod engine_config;
mod execution;
mod tool_filter;

pub use crate::turn::TurnResources;
pub use agent_engine::{AgentEngine, AgentEngineBuilder, FRAMEWORK_TOOL_NAMES, REACT_AGENT_KIND};
pub use engine_config::{AgentProfile, EngineConfig};
pub use execution::{EngineExecution, ExecutionCompletion, TurnRequest};
pub use tool_filter::{SkillFilter, ToolFilter};
