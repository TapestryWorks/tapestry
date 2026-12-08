//! `AgentEngine`: a process-level shared resource pool (LLM, tools, skills,
//! connected MCP servers, named agent implementations and middleware) with a
//! hot-swappable [`EngineConfig`] that resolves each turn's effective
//! configuration, tool view and agent implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use tapestry_protocol::{ThreadSettings, TurnId};

use crate::agent::agent_loop::drive_turn;
use crate::agent::{Agent, AgentDeps, AgentFactory, ReactAgent};
use crate::clock::Clock;
use crate::config::ThreadConfig;
use crate::error::CoreError;
use crate::mcp::{connect_mcp, McpServer};
use crate::middleware::Middleware;
use crate::model::Llm;
use crate::personal_memory::EXTRACT_PERSONAL_MEMORY_TOOL_NAME;
use crate::recall::RECALL_HISTORY_TOOL_NAME;
use crate::recorder::Recorder;
use crate::skills::{Skill, Skills, LOAD_SKILL_TOOL_NAME};
use crate::telemetry::TraceReporter;
use crate::tool::{Tool, ToolRegistry};

use super::engine_config::EngineConfig;
use super::tool_filter;

/// Tool names reserved for the framework. Normal tools MUST NOT use these
/// names; each appears only when its own functional condition is met (a
/// non-empty skill subset, history recall enabled, personal memory enabled),
/// never gated by the global or profile tool lists.
pub const FRAMEWORK_TOOL_NAMES: &[&str] = &[
    LOAD_SKILL_TOOL_NAME,
    RECALL_HISTORY_TOOL_NAME,
    EXTRACT_PERSONAL_MEMORY_TOOL_NAME,
];

/// Name of the built-in agent implementation used when a profile doesn't
/// select one.
pub const REACT_AGENT_KIND: &str = "react";

/// Resources resolved for one turn: the effective config, the agent
/// dependencies (model, filtered tools, skill subset, middleware) and the
/// agent factory that should drive it.
pub struct TurnResources {
    pub config: ThreadConfig,
    pub deps: AgentDeps,
    pub factory: AgentFactory,
}

/// Process-level shared resource pool. Immutable after
/// [`AgentEngineBuilder::build`]; its [`EngineConfig`] can be hot-swapped
/// with [`AgentEngine::update_config`], taking effect from the next turn
/// that calls [`AgentEngine::resolve`].
pub struct AgentEngine {
    llm: Arc<dyn Llm>,
    tools: Arc<ToolRegistry>,
    skills: Arc<Skills>,
    agent_kinds: BTreeMap<String, AgentFactory>,
    middlewares: Vec<Arc<dyn Middleware>>,
    config: ArcSwap<EngineConfig>,
    history_recall: bool,
    trace_reporter: Option<TraceReporter>,
}

impl AgentEngine {
    pub fn builder(llm: Arc<dyn Llm>) -> AgentEngineBuilder {
        AgentEngineBuilder::new(llm)
    }

    /// Current configuration snapshot.
    pub fn config(&self) -> Arc<EngineConfig> {
        self.config.load_full()
    }

    pub fn llm(&self) -> &Arc<dyn Llm> {
        &self.llm
    }

    pub fn skills(&self) -> &Arc<Skills> {
        &self.skills
    }

    /// Whether `profile` is a known agent profile name. `None` is always known.
    pub fn has_profile(&self, profile: Option<&str>) -> bool {
        match profile {
            Some(name) => self.config.load().agents.contains_key(name),
            None => true,
        }
    }

    /// Validate, then atomically replace, this engine's configuration.
    /// Rejects the update (keeping the previous configuration) if any
    /// profile references an unregistered agent implementation or an invalid
    /// memory-compression policy. Never adds or removes resources from the
    /// pool: MCP servers, tools and skills stay exactly as built.
    pub fn update_config(&self, config: EngineConfig) -> Result<(), CoreError> {
        let known_kinds: Vec<&str> = self.agent_kinds.keys().map(String::as_str).collect();
        config.validate(&known_kinds)?;
        self.config.store(Arc::new(config));
        Ok(())
    }

    /// Resolve the effective configuration, dependencies and agent factory
    /// for one turn. `thread_settings` is the thread's own accumulated
    /// `UpdateSettings`. Reads the current configuration snapshot once and
    /// the caller uses the result for the whole turn, so a concurrent
    /// [`AgentEngine::update_config`] cannot affect a turn already in
    /// progress.
    pub fn resolve(
        &self,
        profile_name: Option<&str>,
        thread_settings: &ThreadSettings,
    ) -> Result<TurnResources, CoreError> {
        let snapshot = self.config.load_full();
        let profile = match profile_name {
            Some(name) => Some(snapshot.agents.get(name).ok_or_else(|| {
                CoreError::InvalidInput(format!("unknown agent profile `{name}`"))
            })?),
            None => None,
        };

        let mut config = ThreadConfig::default();
        config.apply_settings(thread_settings);
        config.apply_settings(&snapshot.defaults);
        if let Some(profile) = profile {
            config.apply_settings(&profile.settings);
        }

        let global_filter = &snapshot.tools;
        let profile_tools = profile.and_then(|p| p.tools.as_ref());
        let mut registry = ToolRegistry::new();
        for name in self.tool_names() {
            if !global_filter.allows(&name) {
                continue;
            }
            // Unlike the global allow/deny lists, an explicit but empty
            // profile tool subset selects nothing, distinct from `None`
            // (no subset specified, i.e. use the whole globally-allowed pool).
            if let Some(patterns) = profile_tools {
                if !tool_filter::matches_any(patterns, &name) {
                    continue;
                }
            }
            if let Some(tool) = self.tools.get(&name) {
                registry.register(tool);
            }
        }

        let skills = match profile.and_then(|p| p.skills.as_ref()) {
            Some(names) => Arc::new(self.skills.subset(names)),
            None => self.skills.clone(),
        };

        let mut deps = AgentDeps::new(self.llm.clone(), Arc::new(registry))
            .with_middlewares(self.middlewares.clone());
        if let Some(tool) = skills.load_skill_tool() {
            deps.register_tool(tool);
        }
        deps.set_skills(skills);

        let kind = profile
            .and_then(|p| p.kind.as_deref())
            .unwrap_or(REACT_AGENT_KIND);
        let factory = self.agent_kinds.get(kind).cloned().ok_or_else(|| {
            CoreError::InvalidInput(format!("unknown agent implementation `{kind}`"))
        })?;

        Ok(TurnResources {
            config,
            deps,
            factory,
        })
    }

    /// Build a thread backed by this engine's shared resource pool,
    /// optionally scoped to one named profile. Fails if `profile` doesn't
    /// exist; `None` uses global resources and defaults only.
    pub fn thread_builder(
        self: &Arc<Self>,
        profile: Option<&str>,
    ) -> Result<crate::thread::ThreadBuilder, CoreError> {
        if !self.has_profile(profile) {
            return Err(CoreError::InvalidInput(format!(
                "unknown agent profile `{}`",
                profile.unwrap_or_default()
            )));
        }
        Ok(crate::thread::ThreadBuilder::from_engine(
            self.clone(),
            profile.map(String::from),
        ))
    }

    fn tool_names(&self) -> Vec<String> {
        self.tools
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect()
    }

    /// Run one turn: resolve this turn's resources, then drive it exactly
    /// like [`crate::AgentLoop::forward`].
    #[allow(clippy::too_many_arguments)]
    pub async fn forward(
        &self,
        recorder: &mut Recorder,
        turn_id: TurnId,
        content: String,
        name: Option<String>,
        profile: Option<&str>,
        thread_settings: &ThreadSettings,
        clock: &dyn Clock,
    ) -> Result<(), CoreError> {
        let resources = self.resolve(profile, thread_settings)?;
        recorder.set_turn(Some(turn_id));
        if self.trace_reporter.is_some() {
            recorder.start_trace(turn_id);
        }
        let result = drive_turn(
            recorder,
            turn_id,
            content,
            name,
            &resources.config,
            resources.deps,
            &resources.factory,
            clock,
            self.history_recall,
        )
        .await;
        if let (Some(reporter), Some(trace)) = (&self.trace_reporter, recorder.take_trace()) {
            reporter.submit(trace, result.is_err());
        }
        result
    }
}

/// Builds an [`AgentEngine`]: registers the shared resource pool and named
/// agent implementations, connects MCP servers, then validates everything
/// atomically.
pub struct AgentEngineBuilder {
    llm: Arc<dyn Llm>,
    tools: Vec<Arc<dyn Tool>>,
    skills: Vec<Arc<dyn Skill>>,
    mcp_servers: Vec<Arc<dyn McpServer>>,
    agent_kinds: BTreeMap<String, AgentFactory>,
    middlewares: Vec<Arc<dyn Middleware>>,
    config: EngineConfig,
    history_recall: bool,
    trace_reporter: Option<TraceReporter>,
}

impl AgentEngineBuilder {
    pub fn new(llm: Arc<dyn Llm>) -> Self {
        let mut agent_kinds: BTreeMap<String, AgentFactory> = BTreeMap::new();
        agent_kinds.insert(
            REACT_AGENT_KIND.to_owned(),
            Arc::new(|deps, config: &ThreadConfig| {
                Box::new(ReactAgent::new(deps, config.max_tool_iterations)) as Box<dyn Agent>
            }),
        );
        Self {
            llm,
            tools: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            agent_kinds,
            middlewares: Vec::new(),
            config: EngineConfig::default(),
            history_recall: false,
            trace_reporter: None,
        }
    }

    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    pub fn skill(mut self, skill: Arc<dyn Skill>) -> Self {
        self.skills.push(skill);
        self
    }

    pub fn skills(mut self, skills: impl IntoIterator<Item = Arc<dyn Skill>>) -> Self {
        self.skills.extend(skills);
        self
    }

    pub fn mcp_server(mut self, server: Arc<dyn McpServer>) -> Self {
        self.mcp_servers.push(server);
        self
    }

    /// Register a named agent implementation, selectable from an
    /// [`super::AgentProfile`]'s `kind`. Replaces `"react"` if given that name.
    pub fn agent_kind(
        mut self,
        name: impl Into<String>,
        factory: impl Fn(AgentDeps, &ThreadConfig) -> Box<dyn Agent> + Send + Sync + 'static,
    ) -> Self {
        self.agent_kinds.insert(name.into(), Arc::new(factory));
        self
    }

    pub fn middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn middlewares(
        mut self,
        middlewares: impl IntoIterator<Item = Arc<dyn Middleware>>,
    ) -> Self {
        self.middlewares.extend(middlewares);
        self
    }

    pub fn config(mut self, config: EngineConfig) -> Self {
        self.config = config;
        self
    }

    /// Enable the built-in `recall_history` tool for every thread created
    /// from this engine.
    pub fn with_history_recall(mut self) -> Self {
        self.history_recall = true;
        self
    }

    pub fn trace_reporter(mut self, reporter: TraceReporter) -> Self {
        self.trace_reporter = Some(reporter);
        self
    }

    /// Connect every MCP server, validate skills and configuration, and
    /// detect tool-name collisions (including with the framework's reserved
    /// names). Fails atomically: no partially-usable engine is returned.
    pub async fn build(self) -> Result<Arc<AgentEngine>, CoreError> {
        let mut registry = ToolRegistry::new();
        for tool in &self.tools {
            let name = tool.name();
            if FRAMEWORK_TOOL_NAMES.contains(&name) {
                return Err(CoreError::InvalidInput(format!(
                    "tool name `{name}` is reserved for the framework"
                )));
            }
            if registry.get(name).is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "duplicate tool name `{name}`"
                )));
            }
            registry.register(tool.clone());
        }

        let skills = Skills::new(self.skills)?;

        for server in &self.mcp_servers {
            connect_mcp(server.as_ref(), &mut registry).await?;
        }

        let known_kinds: Vec<&str> = self.agent_kinds.keys().map(String::as_str).collect();
        self.config.validate(&known_kinds)?;

        Ok(Arc::new(AgentEngine {
            llm: self.llm,
            tools: Arc::new(registry),
            skills: Arc::new(skills),
            agent_kinds: self.agent_kinds,
            middlewares: self.middlewares,
            config: ArcSwap::new(Arc::new(self.config)),
            history_recall: self.history_recall,
            trace_reporter: self.trace_reporter,
        }))
    }
}

#[cfg(test)]
mod tests {
    fn expect_err<T>(result: Result<T, CoreError>) -> CoreError {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(error) => error,
        }
    }

    use async_trait::async_trait;
    use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};

    use super::tool_filter::ToolFilter;
    use super::*;
    use crate::model::MockLlm;

    fn llm() -> Arc<dyn Llm> {
        Arc::new(MockLlm)
    }

    struct NamedTool(&'static str);

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, call: &ToolCall) -> ToolResult {
            ToolResult::completed(call, "ok")
        }
    }

    struct NamedSkill(&'static str);

    impl Skill for NamedSkill {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "A skill"
        }
        fn content(&self) -> String {
            format!("{} content", self.0)
        }
    }

    #[tokio::test]
    async fn duplicate_tool_names_fail_the_build() {
        let error = expect_err(
            AgentEngineBuilder::new(llm())
                .tool(Arc::new(NamedTool("dup")))
                .tool(Arc::new(NamedTool("dup")))
                .build()
                .await,
        );
        assert!(error.to_string().contains("dup"));
    }

    #[tokio::test]
    async fn a_tool_named_load_skill_fails_the_build() {
        let error = expect_err(
            AgentEngineBuilder::new(llm())
                .tool(Arc::new(NamedTool(LOAD_SKILL_TOOL_NAME)))
                .build()
                .await,
        );
        assert!(error.to_string().contains("load_skill"));
    }

    #[tokio::test]
    async fn two_threads_from_the_same_engine_share_the_tool_pool() {
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shared")))
            .build()
            .await
            .unwrap();
        let a = engine.resolve(None, &ThreadSettings::default()).unwrap();
        let b = engine.resolve(None, &ThreadSettings::default()).unwrap();
        assert_eq!(a.deps.tools().specs(), b.deps.tools().specs());
        assert!(Arc::ptr_eq(a.deps.model(), b.deps.model()));
    }

    #[tokio::test]
    async fn engine_defaults_override_thread_settings() {
        let engine = AgentEngineBuilder::new(llm())
            .config(EngineConfig {
                defaults: ThreadSettings {
                    system_prompt: Some("A".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(
                None,
                &ThreadSettings {
                    system_prompt: Some("B".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(resolved.config.system_prompt.as_deref(), Some("A"));
    }

    #[tokio::test]
    async fn thread_settings_fill_in_fields_the_engine_leaves_unset() {
        let engine = AgentEngineBuilder::new(llm()).build().await.unwrap();
        let resolved = engine
            .resolve(
                None,
                &ThreadSettings {
                    max_tool_iterations: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(resolved.config.max_tool_iterations, 2);
    }

    #[tokio::test]
    async fn profile_settings_override_engine_defaults() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            super::super::engine_config::AgentProfile {
                settings: ThreadSettings {
                    model: Some("m2".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .config(EngineConfig {
                defaults: ThreadSettings {
                    model: Some("m1".into()),
                    ..Default::default()
                },
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("coder"), &ThreadSettings::default())
            .unwrap();
        assert_eq!(resolved.config.model, "m2");
    }

    #[tokio::test]
    async fn global_deny_list_hides_tools_even_without_a_profile() {
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shell")))
            .tool(Arc::new(NamedTool("read_file")))
            .config(EngineConfig {
                tools: ToolFilter {
                    allow: vec!["*".into()],
                    deny: vec!["shell".into()],
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine.resolve(None, &ThreadSettings::default()).unwrap();
        let names: Vec<_> = resolved
            .deps
            .tools()
            .specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["read_file".to_owned()]);
    }

    #[tokio::test]
    async fn profile_cannot_cross_the_global_deny_list() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            super::super::engine_config::AgentProfile {
                tools: Some(vec!["shell".into()]),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shell")))
            .config(EngineConfig {
                tools: ToolFilter {
                    deny: vec!["shell".into()],
                    ..Default::default()
                },
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("coder"), &ThreadSettings::default())
            .unwrap();
        assert!(resolved.deps.tools().specs().is_empty());
    }

    #[tokio::test]
    async fn an_explicit_empty_profile_tool_subset_selects_nothing() {
        // Distinct from `tools: None` (no subset specified, use the whole
        // globally-allowed pool): `Some(vec![])` is an explicit "select
        // nothing", not the global allow-list's "empty means allow all".
        let mut agents = BTreeMap::new();
        agents.insert(
            "muted".to_owned(),
            super::super::engine_config::AgentProfile {
                tools: Some(Vec::new()),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shell")))
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("muted"), &ThreadSettings::default())
            .unwrap();
        assert!(resolved.deps.tools().specs().is_empty());

        // Meanwhile, no profile at all (or `tools: None`) keeps the full pool.
        let resolved = engine.resolve(None, &ThreadSettings::default()).unwrap();
        assert_eq!(resolved.deps.tools().specs().len(), 1);
    }

    #[tokio::test]
    async fn framework_tools_ignore_the_global_allow_list() {
        let engine = AgentEngineBuilder::new(llm())
            .skill(Arc::new(NamedSkill("demo")))
            .config(EngineConfig {
                tools: ToolFilter {
                    allow: vec!["read_file".into()],
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine.resolve(None, &ThreadSettings::default()).unwrap();
        assert!(resolved.deps.skills().catalog().is_some());
    }

    #[tokio::test]
    async fn profile_selects_a_skill_subset() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            super::super::engine_config::AgentProfile {
                skills: Some(vec!["a".into()]),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .skill(Arc::new(NamedSkill("a")))
            .skill(Arc::new(NamedSkill("b")))
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("coder"), &ThreadSettings::default())
            .unwrap();
        assert_eq!(
            resolved.deps.skills().names().collect::<Vec<_>>(),
            vec!["a"]
        );
    }

    #[tokio::test]
    async fn empty_profile_skill_list_disables_load_skill() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            super::super::engine_config::AgentProfile {
                skills: Some(Vec::new()),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .skill(Arc::new(NamedSkill("a")))
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("coder"), &ThreadSettings::default())
            .unwrap();
        assert!(resolved.deps.skills().is_empty());
        assert!(!resolved
            .deps
            .tools()
            .specs()
            .iter()
            .any(|s| s.name == LOAD_SKILL_TOOL_NAME));
    }

    struct PlannerAgent(AgentDeps);

    #[async_trait]
    impl Agent for PlannerAgent {
        fn deps(&self) -> &AgentDeps {
            &self.0
        }

        async fn forward(
            &mut self,
            _ctx: &mut crate::agent::TurnContext<'_>,
        ) -> Result<crate::agent::TurnOutcome, CoreError> {
            Ok(crate::agent::TurnOutcome {
                finish: tapestry_protocol::FinishReason::Completed,
                last_agent_message: Some("planner".into()),
            })
        }
    }

    #[tokio::test]
    async fn custom_agent_kind_is_selected_by_profile() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "planner_profile".to_owned(),
            super::super::engine_config::AgentProfile {
                kind: Some("planner".into()),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .agent_kind("planner", |deps, _config| Box::new(PlannerAgent(deps)))
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("planner_profile"), &ThreadSettings::default())
            .unwrap();
        let store: Arc<dyn crate::store::EventStore> =
            Arc::new(crate::store::InMemoryEventStore::new());
        let mut recorder = crate::recorder::Recorder::new(
            store,
            Arc::new(crate::clock::SystemClock),
            tapestry_protocol::ThreadId::new(),
        );
        let mut agent = (resolved.factory)(resolved.deps, &resolved.config);
        let mut ctx =
            crate::agent::TurnContext::new(&mut recorder, &resolved.config, TurnId::new());
        let outcome = agent.forward(&mut ctx).await.unwrap();
        assert_eq!(outcome.last_agent_message.as_deref(), Some("planner"));
    }

    #[tokio::test]
    async fn resolving_an_unknown_profile_fails() {
        let engine = AgentEngineBuilder::new(llm()).build().await.unwrap();
        let error = expect_err(engine.resolve(Some("missing"), &ThreadSettings::default()));
        assert!(error.to_string().contains("missing"));
    }

    #[tokio::test]
    async fn update_config_rejects_unknown_agent_kind_and_keeps_the_previous_config() {
        let engine = AgentEngineBuilder::new(llm())
            .config(EngineConfig {
                defaults: ThreadSettings {
                    system_prompt: Some("A".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            super::super::engine_config::AgentProfile {
                kind: Some("ghost".into()),
                ..Default::default()
            },
        );
        let error = engine
            .update_config(EngineConfig {
                agents,
                ..Default::default()
            })
            .unwrap_err();
        assert!(error.to_string().contains("ghost"));
        assert_eq!(engine.config().defaults.system_prompt.as_deref(), Some("A"));
    }

    #[tokio::test]
    async fn update_config_takes_effect_for_subsequent_resolves() {
        let engine = AgentEngineBuilder::new(llm()).build().await.unwrap();
        let before = engine.resolve(None, &ThreadSettings::default()).unwrap();
        assert_eq!(before.config.system_prompt, None);

        engine
            .update_config(EngineConfig {
                defaults: ThreadSettings {
                    system_prompt: Some("C".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let after = engine.resolve(None, &ThreadSettings::default()).unwrap();
        assert_eq!(after.config.system_prompt.as_deref(), Some("C"));
    }
}
