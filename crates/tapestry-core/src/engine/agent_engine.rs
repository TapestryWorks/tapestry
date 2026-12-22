//! `AgentEngine`: a process-level shared resource pool (LLM, tools, skills,
//! connected MCP servers, named agent implementations and middleware) with a
//! hot-swappable [`EngineConfig`] that resolves each turn's effective
//! configuration, tool view and agent implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use tapestry_protocol::{SessionSettings, TurnId};

use crate::agent::AgentConfig;
use crate::agent::{Agent, AgentFactory, ReactAgent};
use crate::clock::Clock;
use crate::error::CoreError;
use crate::mcp::{connect_mcp, McpServer};
use crate::memory::EXTRACT_PERSONAL_MEMORY_TOOL_NAME;
use crate::middleware::Middleware;
use crate::model::Llm;
use crate::recall::RECALL_HISTORY_TOOL_NAME;
use crate::recorder::Recorder;
use crate::skill::{Skill, Skills, LOAD_SKILL_TOOL_NAME};
use crate::telemetry::TraceReporter;
use crate::tool::{Tool, Tools};
use crate::turn::{Turn, TurnResources};

#[cfg(test)]
use super::engine_config::AgentProfile;
use super::engine_config::EngineConfig;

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

/// Process-level shared resource pool. Immutable after
/// [`AgentEngineBuilder::build`]; its [`EngineConfig`] can be hot-swapped
/// with [`AgentEngine::update_config`], taking effect from the next turn
/// that calls [`AgentEngine::resolve`].
pub struct AgentEngine {
    llm: Arc<dyn Llm>,
    tools: Arc<Tools>,
    skills: Arc<Skills>,
    agent_kinds: BTreeMap<String, AgentFactory>,
    external_kinds: BTreeMap<String, Arc<dyn crate::ExternalAgentLoop>>,
    stock_react: AgentFactory,
    middlewares: Vec<Arc<dyn Middleware>>,
    config: ArcSwap<EngineConfig>,
    history_recall: bool,
    trace_reporter: Option<TraceReporter>,
}

impl AgentEngine {
    pub fn builder(llm: Arc<dyn Llm>) -> AgentEngineBuilder {
        AgentEngineBuilder::new(llm)
    }

    /// Minimal engine around a ready-made [`Tools`] set for legacy unit tests.
    #[cfg(test)]
    pub(crate) fn minimal(llm: Arc<dyn Llm>, tools: Arc<Tools>) -> Arc<Self> {
        let builder = AgentEngineBuilder::new(llm);
        Arc::new(AgentEngine {
            llm: builder.llm,
            tools,
            skills: Arc::new(Skills::default()),
            agent_kinds: builder.agent_kinds,
            external_kinds: builder.external_kinds,
            stock_react: builder.stock_react,
            middlewares: Vec::new(),
            config: ArcSwap::new(Arc::new(EngineConfig::default())),
            history_recall: false,
            trace_reporter: None,
        })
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
        let known_kinds: Vec<&str> = self
            .agent_kinds
            .keys()
            .chain(self.external_kinds.keys())
            .map(String::as_str)
            .collect();
        config.validate(&known_kinds)?;
        self.config.store(Arc::new(config));
        Ok(())
    }

    /// Resolve the effective configuration, dependencies and agent factory
    /// for one turn. `session_settings` is the session's own accumulated
    /// `UpdateSettings`. Reads the current configuration snapshot once and
    /// the caller uses the result for the whole turn, so a concurrent
    /// [`AgentEngine::update_config`] cannot affect a turn already in
    /// progress.
    pub fn resolve(
        &self,
        profile_name: Option<&str>,
        session_settings: &SessionSettings,
    ) -> Result<TurnResources, CoreError> {
        let snapshot = self.config.load_full();
        let profile = match profile_name {
            Some(name) => Some(snapshot.agents.get(name).ok_or_else(|| {
                CoreError::InvalidInput(format!("unknown agent profile `{name}`"))
            })?),
            None => None,
        };

        let mut config = AgentConfig::default();
        config.apply_settings(session_settings);
        config.apply_settings(&snapshot.defaults.settings());
        if let Some(profile) = profile {
            config.apply_settings(&profile.settings());
        }

        let defaults = &snapshot.defaults;
        // Allow and deny lists accumulate across layers (defaults, profile).
        let mut tool_filter = defaults.tool_filters.clone();
        let mut skill_filter = defaults.skill_filters.clone();
        if let Some(profile) = profile {
            tool_filter = tool_filter.merged(&profile.tool_filters);
            skill_filter = skill_filter.merged(&profile.skill_filters);
        }
        let mut registry = Tools::new();
        for name in self.tool_names() {
            if !tool_filter.allows(&name) {
                continue;
            }
            if let Some(tool) = self.tools.get(&name) {
                registry.register(tool);
            }
        }

        let skills = Arc::new(self.skills.filtered(|name| skill_filter.allows(name)));

        if let Some(tool) = skills.load_skill_tool() {
            registry.register(tool);
        }

        let kind = profile
            .and_then(|p| p.kind.as_deref())
            .or(defaults.kind.as_deref())
            .unwrap_or(REACT_AGENT_KIND);
        let external = self.external_kinds.get(kind).cloned();
        let factory = if external.is_some() {
            // Only the external backend drives this turn. The stock factory remains
            // present for source compatibility with existing TurnResources consumers.
            self.stock_react.clone()
        } else {
            self.agent_kinds.get(kind).cloned().ok_or_else(|| {
                CoreError::InvalidInput(format!("unknown agent implementation `{kind}`"))
            })?
        };
        if let Some(backend) = &external {
            // Explicit internal-only overrides must not silently disappear,
            // even if the chosen value equals the built-in default.
            let unsupported = |settings: &SessionSettings| {
                settings.model.is_some()
                    || settings.max_tool_iterations.is_some()
                    || settings.include_time_context.is_some()
            };
            if unsupported(session_settings)
                || unsupported(&defaults.settings())
                || profile.is_some_and(|p| unsupported(&p.settings()))
                || tool_filter != Default::default()
                || skill_filter != Default::default()
                || self.history_recall
                || self.trace_reporter.is_some()
                || !self.middlewares.is_empty()
                || config.personal_memory
                || config.memory_compression.is_some()
                || config.max_tool_iterations != AgentConfig::default().max_tool_iterations
                || config.system_prompt.is_some()
                || config.agent_name.is_some()
                || config.model != AgentConfig::default().model
            {
                return Err(CoreError::InvalidInput("external backend cannot honor internal tool/skill filters, middleware, trace, memory, model/prompt, time context or iteration settings; configure the backend explicitly".into()));
            }
            config.model = backend.model_label().to_owned();
        }

        Ok(TurnResources {
            config,
            model: self.llm.clone(),
            tools: Arc::new(registry),
            middlewares: self.middlewares.clone(),
            skills,
            factory,
            kind: kind.to_owned(),
            external,
        })
    }

    /// Build a session backed by this engine's shared resource pool,
    /// optionally scoped to one named profile. Fails if `profile` doesn't
    /// exist; `None` uses global resources and defaults only.
    #[cfg(test)]
    pub(crate) fn session_builder(
        self: &Arc<Self>,
        profile: Option<&str>,
    ) -> Result<crate::session::SessionBuilder, CoreError> {
        if !self.has_profile(profile) {
            return Err(CoreError::InvalidInput(format!(
                "unknown agent profile `{}`",
                profile.unwrap_or_default()
            )));
        }
        Ok(crate::session::SessionBuilder::from_engine(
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

    pub(crate) fn supports_checkpoint(&self, resources: &TurnResources) -> bool {
        resources.external.is_none()
            && Arc::ptr_eq(&self.stock_react, &resources.factory)
            && resources.middlewares.is_empty()
            && !self.history_recall
            && !resources.config.personal_memory
    }

    /// Drive one turn with already-resolved resources.
    pub(crate) async fn forward(
        &self,
        recorder: &mut Recorder,
        turn_id: TurnId,
        content: String,
        name: Option<String>,
        resources: TurnResources,
        clock: &dyn Clock,
    ) -> Result<(), CoreError> {
        if resources.external.is_some() {
            return Err(CoreError::InvalidInput(
                "external loop requires AgentEngine::start_turn".into(),
            ));
        }
        Turn::new(turn_id, content, name, resources)
            .run(
                recorder,
                clock,
                self.history_recall,
                self.trace_reporter.as_ref(),
            )
            .await
    }
}

/// Builds an [`AgentEngine`]: registers the shared resource pool and named
/// agent implementations, connects MCP servers, then validates everything
/// atomically.
#[derive(Clone)]
pub struct AgentEngineBuilder {
    llm: Arc<dyn Llm>,
    tools: Vec<Arc<dyn Tool>>,
    skills: Vec<Arc<dyn Skill>>,
    mcp_servers: Vec<Arc<dyn McpServer>>,
    agent_kinds: BTreeMap<String, AgentFactory>,
    external_kinds: BTreeMap<String, Arc<dyn crate::ExternalAgentLoop>>,
    stock_react: AgentFactory,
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
            Arc::new(|model, tools, middlewares, skills, _config: &AgentConfig| {
                Box::new(ReactAgent::new(model, tools, middlewares, skills)) as Box<dyn Agent>
            }),
        );
        Self {
            llm,
            tools: Vec::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            stock_react: agent_kinds[REACT_AGENT_KIND].clone(),
            agent_kinds,
            external_kinds: BTreeMap::new(),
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
        factory: impl Fn(
                Arc<dyn Llm>,
                Arc<Tools>,
                Vec<Arc<dyn Middleware>>,
                Arc<Skills>,
                &AgentConfig,
            ) -> Box<dyn Agent>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.agent_kinds.insert(name.into(), Arc::new(factory));
        self
    }

    /// Register an independent, optional turn-level agent loop.
    pub fn external_agent_kind(
        mut self,
        name: impl Into<String>,
        backend: Arc<dyn crate::ExternalAgentLoop>,
    ) -> Self {
        self.external_kinds.insert(name.into(), backend);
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

    /// Enable the built-in `recall_history` tool for every session created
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
        let mut tools = self.build_tools()?;
        let skills = Skills::new(self.skills.clone())?;
        for server in &self.mcp_servers {
            connect_mcp(server.as_ref(), &mut tools).await?;
        }
        self.assemble(tools, skills)
    }

    /// Synchronous [`AgentEngineBuilder::build`] for engines without MCP
    /// servers.
    #[cfg(test)]
    pub(crate) fn build_local(self) -> Result<Arc<AgentEngine>, CoreError> {
        assert!(self.mcp_servers.is_empty(), "MCP servers need `build`");
        let tools = self.build_tools()?;
        let skills = Skills::new(self.skills.clone())?;
        self.assemble(tools, skills)
    }

    fn build_tools(&self) -> Result<Tools, CoreError> {
        let mut tools = Tools::new();
        for tool in &self.tools {
            let name = tool.name();
            if FRAMEWORK_TOOL_NAMES.contains(&name) {
                return Err(CoreError::InvalidInput(format!(
                    "tool name `{name}` is reserved for the framework"
                )));
            }
            if tools.get(name).is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "duplicate tool name `{name}`"
                )));
            }
            tools.register(tool.clone());
        }
        Ok(tools)
    }

    fn assemble(self, tools: Tools, skills: Skills) -> Result<Arc<AgentEngine>, CoreError> {
        for (kind, backend) in &self.external_kinds {
            if kind.trim().is_empty()
                || backend.identity().trim().is_empty()
                || self.agent_kinds.contains_key(kind)
            {
                return Err(CoreError::InvalidInput(format!(
                    "invalid or duplicate external agent kind `{kind}`"
                )));
            }
        }
        let known_kinds: Vec<&str> = self
            .agent_kinds
            .keys()
            .chain(self.external_kinds.keys())
            .map(String::as_str)
            .collect();
        self.config.validate(&known_kinds)?;

        Ok(Arc::new(AgentEngine {
            llm: self.llm,
            tools: Arc::new(tools),
            skills: Arc::new(skills),
            agent_kinds: self.agent_kinds,
            external_kinds: self.external_kinds,
            stock_react: self.stock_react,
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

    use super::super::tool_filter::ToolFilter;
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
    async fn batch_tools_are_registered_and_checked_for_duplicates() {
        let tools: Vec<Arc<dyn Tool>> =
            vec![Arc::new(NamedTool("first")), Arc::new(NamedTool("second"))];
        let engine = AgentEngineBuilder::new(llm())
            .tools(tools.clone())
            .build()
            .await
            .unwrap();
        let resolved = engine.resolve(None, &SessionSettings::default()).unwrap();
        let names: Vec<_> = resolved.tools.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["first", "second"]);

        let error = expect_err(
            AgentEngineBuilder::new(llm())
                .tools(tools)
                .tool(Arc::new(NamedTool("first")))
                .build()
                .await,
        );
        assert!(error.to_string().contains("duplicate tool name `first`"));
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
    async fn two_sessions_from_the_same_engine_share_the_tool_pool() {
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shared")))
            .build()
            .await
            .unwrap();
        let a = engine.resolve(None, &SessionSettings::default()).unwrap();
        let b = engine.resolve(None, &SessionSettings::default()).unwrap();
        assert_eq!(a.tools.specs(), b.tools.specs());
        assert!(Arc::ptr_eq(&a.model, &b.model));
    }

    #[tokio::test]
    async fn engine_defaults_override_session_settings() {
        let engine = AgentEngineBuilder::new(llm())
            .config(EngineConfig {
                defaults: AgentProfile {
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
                &SessionSettings {
                    system_prompt: Some("B".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(resolved.config.system_prompt.as_deref(), Some("A"));
    }

    #[tokio::test]
    async fn session_settings_fill_in_fields_the_engine_leaves_unset() {
        let engine = AgentEngineBuilder::new(llm()).build().await.unwrap();
        let resolved = engine
            .resolve(
                None,
                &SessionSettings {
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
            AgentProfile {
                model: Some("m2".into()),
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .config(EngineConfig {
                defaults: AgentProfile {
                    model: Some("m1".into()),
                    ..Default::default()
                },
                agents,
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("coder"), &SessionSettings::default())
            .unwrap();
        assert_eq!(resolved.config.model, "m2");
    }

    #[tokio::test]
    async fn defaults_deny_list_hides_tools_even_without_a_profile() {
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shell")))
            .tool(Arc::new(NamedTool("read_file")))
            .config(EngineConfig {
                defaults: AgentProfile {
                    tool_filters: ToolFilter {
                        allow: vec!["*".into()],
                        deny: vec!["shell".into()],
                    },
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine.resolve(None, &SessionSettings::default()).unwrap();
        let names: Vec<_> = resolved.tools.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["read_file".to_owned()]);
    }

    #[tokio::test]
    async fn profile_cannot_cross_the_defaults_deny_list() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            AgentProfile {
                tool_filters: ToolFilter {
                    allow: vec!["shell".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shell")))
            .config(EngineConfig {
                defaults: AgentProfile {
                    tool_filters: ToolFilter {
                        deny: vec!["shell".into()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                agents,
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("coder"), &SessionSettings::default())
            .unwrap();
        assert!(resolved.tools.specs().is_empty());
    }

    #[tokio::test]
    async fn a_profile_deny_all_tool_filter_selects_nothing() {
        // `tool_filters: None` keeps the whole globally-allowed pool, while
        // `deny: ["*"]` is the explicit "select nothing".
        let mut agents = BTreeMap::new();
        agents.insert(
            "muted".to_owned(),
            AgentProfile {
                tool_filters: ToolFilter {
                    deny: vec!["*".into()],
                    ..Default::default()
                },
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
            .resolve(Some("muted"), &SessionSettings::default())
            .unwrap();
        assert!(resolved.tools.specs().is_empty());

        // Meanwhile, no profile at all (or `tool_filters: None`) keeps the full pool.
        let resolved = engine.resolve(None, &SessionSettings::default()).unwrap();
        assert_eq!(resolved.tools.specs().len(), 1);
    }

    #[tokio::test]
    async fn framework_tools_ignore_the_global_allow_list() {
        let engine = AgentEngineBuilder::new(llm())
            .skill(Arc::new(NamedSkill("demo")))
            .config(EngineConfig {
                defaults: AgentProfile {
                    tool_filters: ToolFilter {
                        allow: vec!["read_file".into()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine.resolve(None, &SessionSettings::default()).unwrap();
        assert!(resolved.skills.catalog().is_some());
    }

    #[tokio::test]
    async fn profile_selects_a_skill_subset() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            AgentProfile {
                skill_filters: ToolFilter {
                    allow: vec!["a".into()],
                    ..Default::default()
                },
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
            .resolve(Some("coder"), &SessionSettings::default())
            .unwrap();
        assert_eq!(resolved.skills.names().collect::<Vec<_>>(), vec!["a"]);
    }

    #[tokio::test]
    async fn deny_all_profile_skill_filter_disables_load_skill() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            AgentProfile {
                skill_filters: ToolFilter {
                    deny: vec!["*".into()],
                    ..Default::default()
                },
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
            .resolve(Some("coder"), &SessionSettings::default())
            .unwrap();
        assert!(resolved.skills.is_empty());
        assert!(!resolved
            .tools
            .specs()
            .iter()
            .any(|s| s.name == LOAD_SKILL_TOOL_NAME));
    }

    #[tokio::test]
    async fn filters_union_allow_and_deny_lists_across_layers() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            AgentProfile {
                tool_filters: ToolFilter {
                    allow: vec!["read_file".into()],
                    deny: vec!["write_file".into()],
                },
                skill_filters: ToolFilter {
                    allow: vec!["b".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let engine = AgentEngineBuilder::new(llm())
            .tool(Arc::new(NamedTool("shell")))
            .tool(Arc::new(NamedTool("read_file")))
            .tool(Arc::new(NamedTool("write_file")))
            .tool(Arc::new(NamedTool("other")))
            .skill(Arc::new(NamedSkill("a")))
            .skill(Arc::new(NamedSkill("b")))
            .skill(Arc::new(NamedSkill("c")))
            .config(EngineConfig {
                defaults: AgentProfile {
                    tool_filters: ToolFilter {
                        allow: vec!["write_file".into(), "shell".into(), "other".into()],
                        deny: vec!["shell".into()],
                    },
                    skill_filters: ToolFilter {
                        allow: vec!["a".into(), "c".into()],
                        deny: vec!["c".into()],
                    },
                    ..Default::default()
                },
                agents,
            })
            .build()
            .await
            .unwrap();

        let names = |resolved: &TurnResources| -> Vec<String> {
            let mut names: Vec<_> = resolved
                .tools
                .specs()
                .into_iter()
                .map(|s| s.name)
                .filter(|n| n != LOAD_SKILL_TOOL_NAME)
                .collect();
            names.sort();
            names
        };

        // Defaults: allow = other, write_file, shell; deny = shell.
        let resolved = engine.resolve(None, &SessionSettings::default()).unwrap();
        assert_eq!(names(&resolved), vec!["other", "write_file"]);
        assert_eq!(resolved.skills.names().collect::<Vec<_>>(), vec!["a"]);

        // Profile adds read_file/b to the allow lists and write_file to deny.
        let resolved = engine
            .resolve(Some("coder"), &SessionSettings::default())
            .unwrap();
        assert_eq!(names(&resolved), vec!["other", "read_file"]);
        assert_eq!(resolved.skills.names().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    struct PlannerAgent(ReactAgent);

    #[async_trait]
    impl Agent for PlannerAgent {
        fn model(&self) -> &Arc<dyn crate::Llm> {
            self.0.model()
        }

        fn tools(&self) -> &Arc<crate::Tools> {
            self.0.tools()
        }

        fn middlewares(&self) -> &[Arc<dyn crate::Middleware>] {
            self.0.middlewares()
        }

        fn skills(&self) -> &Arc<crate::skill::Skills> {
            self.0.skills()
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
            .agent_kind("planner", |model, tools, middlewares, skills, _| {
                Box::new(PlannerAgent(ReactAgent::new(
                    model,
                    tools,
                    middlewares,
                    skills,
                )))
            })
            .config(EngineConfig {
                agents,
                ..Default::default()
            })
            .build()
            .await
            .unwrap();
        let resolved = engine
            .resolve(Some("planner_profile"), &SessionSettings::default())
            .unwrap();
        let store: Arc<dyn crate::store::EventStore> =
            Arc::new(crate::store::InMemoryEventStore::new());
        let mut recorder = crate::recorder::Recorder::new(
            store,
            Arc::new(crate::clock::SystemClock),
            tapestry_protocol::SessionId::new(),
        );
        let mut agent = (resolved.factory)(
            resolved.model,
            resolved.tools,
            resolved.middlewares,
            resolved.skills,
            &resolved.config,
        );
        let mut ctx =
            crate::agent::TurnContext::new(&mut recorder, &resolved.config, TurnId::new());
        let outcome = agent.forward(&mut ctx).await.unwrap();
        assert_eq!(outcome.last_agent_message.as_deref(), Some("planner"));
    }

    #[tokio::test]
    async fn resolving_an_unknown_profile_fails() {
        let engine = AgentEngineBuilder::new(llm()).build().await.unwrap();
        let error = expect_err(engine.resolve(Some("missing"), &SessionSettings::default()));
        assert!(error.to_string().contains("missing"));
    }

    #[tokio::test]
    async fn update_config_rejects_unknown_agent_kind_and_keeps_the_previous_config() {
        let engine = AgentEngineBuilder::new(llm())
            .config(EngineConfig {
                defaults: AgentProfile {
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
        let before = engine.resolve(None, &SessionSettings::default()).unwrap();
        assert_eq!(before.config.system_prompt, None);

        engine
            .update_config(EngineConfig {
                defaults: AgentProfile {
                    system_prompt: Some("C".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let after = engine.resolve(None, &SessionSettings::default()).unwrap();
        assert_eq!(after.config.system_prompt.as_deref(), Some("C"));
    }
}
