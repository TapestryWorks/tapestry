//! Tapestry agent core: session lifecycle, agent loop, and model interaction.
//!
//! Architecture is informed by OpenAI Codex `codex-core`; see `docs/architecture.md`.

pub mod agent;
pub mod clock;
pub mod context;
pub mod engine;
pub mod error;
pub mod external;
pub use external::{ExternalAgentLoop, ExternalObservation, ExternalOutcome, ExternalTurnContext};
pub mod formatter;
pub mod mcp;
pub mod memory;
pub mod middleware;
pub mod model;
pub mod projection;
mod recall;
pub mod recorder;
mod reminder;
mod session;
pub mod skill;
pub mod store;
pub mod telemetry;
pub mod tool;
pub mod turn;

pub use agent::AgentConfig;
pub use agent::{Agent, AgentFactory, ReactAgent};
pub use clock::{Clock, ClockError, ClockReading, FixedClock, SystemClock};
pub use engine::{
    AgentEngine, AgentEngineBuilder, AgentProfile, EngineConfig, EngineExecution,
    ExecutionCompletion, SkillFilter, ToolFilter, TurnRequest, FRAMEWORK_TOOL_NAMES,
    REACT_AGENT_KIND,
};
pub use error::CoreError;
pub use formatter::prompt::{
    render_environment_context, render_system_reminder, render_user, FORCED_FINISH_REMINDER,
};
pub use formatter::Formatter;
pub use formatter::OpenAiFormatter;
pub use mcp::{connect_mcp, McpLifecycle, McpServer, McpTransport, RmcpServer};
pub use memory::{HistoryMemory, Memory, PersonalContextMemory, EXTRACT_PERSONAL_MEMORY_TOOL_NAME};
pub use middleware::{HookCtx, Middleware, ToolDecision};
pub use model::{Llm, MockLlm, ModelStream, ModelStreamSource};
pub use projection::ConversationProjection;
pub use tapestry_protocol::{
    ConversationItem, EnvironmentContext, MemoryCompression, MemoryCompressionMode, ModelRequest,
    ModelResponse, PersonalMemory, PersonalMemoryKind, PersonalMemoryUpdatedEvent, SystemReminder,
    TokenUsage, ToolCallId, ToolResult, ToolSpec,
};
pub use tool::builtin_tools;
pub use tool::builtin_tools::{BuiltinToolsConfig, ReadFileTool, ShellTool, WriteFileTool};
pub use turn::{
    ReasoningOutput, StepOutput, StreamedMessage, TurnContext, TurnOutcome, TurnResources, TurnStep,
};

pub use model::genai::{
    default_api_key_env, parse_model_name, GenaiChatService, GenaiModelClient, GenaiProviderConfig,
};
pub use model::{OpenAiChatModel, OpenAiResponseModel};
pub use recall::RECALL_HISTORY_TOOL_NAME;
pub use recorder::Recorder;
pub use session::TurnIdentity;
#[cfg(test)]
pub use session::{SessionBuilder, SessionHandle, TapestrySession};
pub use skill::{FileSkill, Skill, Skills, LOAD_SKILL_TOOL_NAME};
pub use store::{
    EventStore, EventSubscription, InMemoryEventStore, NamespacedEventStore, NewEvent,
    SessionLease, SqliteEventStore, SubscriptionSource,
};
pub use telemetry::{TraceDestination, TraceReporter};
pub use tool::{EchoTool, Tool, Tools};

#[cfg(test)]
mod compatibility_tests {
    #[test]
    fn grouped_model_paths_match_crate_root_exports() {
        let model: &dyn crate::model::Llm = &crate::MockLlm;
        let _: &dyn crate::Llm = model;
    }

    #[test]
    fn legacy_model_and_formatter_paths_remain_available() {
        fn assert_model_client<T: crate::model::Llm>() {}
        assert_model_client::<crate::model::MockLlm>();

        let _: crate::projection::ConversationProjection =
            crate::formatter::formatter_trait::ConversationProjection::new();
        assert_eq!(
            crate::formatter::prompt::render_user(None, "hello"),
            "hello"
        );
    }

    #[test]
    fn react_agent_matches_the_agent_trait() {
        let agent = crate::ReactAgent::new(
            std::sync::Arc::new(crate::MockLlm),
            std::sync::Arc::new(crate::Tools::new()),
            Vec::new(),
            std::sync::Arc::new(crate::skill::Skills::default()),
        );
        let _: &dyn crate::Agent = &agent;
        let _: &dyn crate::agent::agent_trait::Agent = &agent;
        fn assert_factory(_: crate::AgentFactory) {}
        let _ = assert_factory;

        fn assert_turn_types<'a>(
            _: crate::agent::agent_trait::TurnContext<'a>,
            _: crate::agent::agent_trait::TurnStep,
            _: crate::agent::agent_trait::StepOutput<'a>,
            _: crate::agent::agent_trait::TurnOutcome,
            _: crate::agent::agent_trait::ReasoningOutput,
            _: crate::agent::agent_trait::StreamedMessage,
        ) {
        }
        let _ = assert_turn_types;
    }

    #[test]
    fn middleware_types_are_exported_at_crate_root() {
        fn assert_middleware(_: &dyn crate::Middleware) {}
        let _ = assert_middleware;
        fn assert_context(_: Option<&crate::HookCtx<'_>>) {}
        let _ = assert_context;
        fn assert_decision(_: crate::ToolDecision) {}
        let _ = assert_decision;
    }
}
