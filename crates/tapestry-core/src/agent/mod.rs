//! Per-turn agent strategies and their public execution interface. Turns are
//! driven by [`crate::AgentEngine`].

pub mod agent_config;
pub mod agent_trait;
pub mod react_agent;

pub use crate::turn::{
    ReasoningOutput, StepOutput, StreamedMessage, TurnContext, TurnOutcome, TurnStep,
};
pub use agent_config::AgentConfig;
pub use agent_trait::{Agent, AgentFactory};
pub use react_agent::ReactAgent;
