use std::sync::Arc;

use super::Agent;
use crate::skills::Skills;
use crate::{Llm, Middleware, ToolRegistry};

/// Default Agent implementation. ReAct scheduling is provided by
/// [`Agent::forward`] and uses the per-turn [`super::TurnContext`] as its
/// single source of iteration and budget state.
pub struct ReactAgent {
    model: Arc<dyn Llm>,
    tools: Arc<ToolRegistry>,
    middlewares: Vec<Arc<dyn Middleware>>,
    skills: Arc<Skills>,
}

impl ReactAgent {
    /// Create a standard ReAct agent. The tool-iteration budget is read from
    /// the turn's `ThreadConfig`.
    pub fn new(
        model: Arc<dyn Llm>,
        tools: Arc<ToolRegistry>,
        middlewares: Vec<Arc<dyn Middleware>>,
        skills: Arc<Skills>,
    ) -> Self {
        Self {
            model,
            tools,
            middlewares,
            skills,
        }
    }
}

impl Agent for ReactAgent {
    fn model(&self) -> &Arc<dyn Llm> {
        &self.model
    }

    fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    fn middlewares(&self) -> &[Arc<dyn Middleware>] {
        &self.middlewares
    }

    fn skills(&self) -> &Arc<Skills> {
        &self.skills
    }
}
