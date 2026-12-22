use std::sync::Arc;

use crate::agent::AgentConfig;
use crate::agent::AgentFactory;
use crate::middleware::Middleware;
use crate::model::Llm;
use crate::skill::Skills;
use crate::tool::Tools;

/// Resources resolved for one turn: the effective config, model, filtered
/// tools, skill subset, middleware, and agent factory.
pub struct TurnResources {
    pub config: AgentConfig,
    pub model: Arc<dyn Llm>,
    pub tools: Arc<Tools>,
    pub middlewares: Vec<Arc<dyn Middleware>>,
    pub skills: Arc<Skills>,
    pub factory: AgentFactory,
    pub kind: String,
    pub external: Option<Arc<dyn crate::ExternalAgentLoop>>,
}
