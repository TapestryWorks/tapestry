//! Process-level engine configuration: global defaults, tool lists and
//! per-name agent profiles.

use std::collections::BTreeMap;

use serde::Deserialize;
use tapestry_protocol::ThreadSettings;

use crate::error::CoreError;

use super::tool_filter::ToolFilter;

/// Process-level configuration for an [`super::AgentEngine`]: global default
/// settings, the global tool allow/deny lists, and named agent profiles.
/// Deserializable from YAML; every field defaults to empty/absent.
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
pub struct EngineConfig {
    #[serde(default)]
    pub defaults: ThreadSettings,
    #[serde(default)]
    pub tools: ToolFilter,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentProfile>,
}

/// A named agent configuration: which agent implementation drives its turns,
/// its own settings overrides, and the tool/skill subsets it selects from the
/// engine's shared resource pool.
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
pub struct AgentProfile {
    /// Name of a registered agent implementation; defaults to `"react"`.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, flatten)]
    pub settings: ThreadSettings,
    /// Tool name patterns (same `*` syntax as [`ToolFilter`]) selected from
    /// the globally-filtered pool. `None` means every globally-allowed tool.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Skill names selected from the pool. `None` means every skill; `Some(empty)`
    /// means none.
    #[serde(default)]
    pub skills: Option<Vec<String>>,
}

impl EngineConfig {
    /// Full validation performed before a config is accepted, whether at
    /// build time or by [`super::AgentEngine::update_config`].
    ///
    /// `known_kinds` lists registered agent implementation names.
    pub(crate) fn validate(&self, known_kinds: &[&str]) -> Result<(), CoreError> {
        if self
            .defaults
            .memory_compression
            .is_some_and(|policy| !policy.is_valid())
        {
            return Err(CoreError::InvalidInput(
                "engine defaults: memory compression requires 0 < target_bytes < trigger_bytes"
                    .into(),
            ));
        }
        for (name, profile) in &self.agents {
            if profile
                .settings
                .memory_compression
                .is_some_and(|policy| !policy.is_valid())
            {
                return Err(CoreError::InvalidInput(format!(
                    "agent profile `{name}`: memory compression requires 0 < target_bytes < trigger_bytes"
                )));
            }
            let kind = profile.kind.as_deref().unwrap_or("react");
            if !known_kinds.contains(&kind) {
                return Err(CoreError::InvalidInput(format!(
                    "agent profile `{name}` references unknown agent implementation `{kind}`"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_config_round_trips_through_yaml() {
        let yaml = r#"
defaults:
  system_prompt: "You are a helpful assistant."
  max_tool_iterations: 4
tools:
  allow: ["read_file", "shell"]
  deny: ["mcp__github__*"]
agents:
  coder:
    kind: react
    system_prompt: "You write code."
    tools: ["read_file", "write_file"]
    skills: ["review"]
"#;
        let config: EngineConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(
            config.defaults.system_prompt.as_deref(),
            Some("You are a helpful assistant.")
        );
        assert_eq!(config.defaults.max_tool_iterations, Some(4));
        assert_eq!(config.tools.allow, vec!["read_file", "shell"]);
        assert_eq!(config.tools.deny, vec!["mcp__github__*"]);
        let coder = &config.agents["coder"];
        assert_eq!(coder.kind.as_deref(), Some("react"));
        assert_eq!(
            coder.settings.system_prompt.as_deref(),
            Some("You write code.")
        );
        assert_eq!(
            coder.tools,
            Some(vec!["read_file".to_owned(), "write_file".to_owned()])
        );
        assert_eq!(coder.skills, Some(vec!["review".to_owned()]));
    }

    #[test]
    fn missing_fields_default_to_empty() {
        let config: EngineConfig = serde_yaml_ng::from_str("").unwrap();
        assert_eq!(config, EngineConfig::default());
        assert!(config.agents.is_empty());
        assert!(config.tools.allow.is_empty());
    }

    #[test]
    fn validate_rejects_invalid_memory_compression() {
        let config = EngineConfig {
            defaults: ThreadSettings {
                memory_compression: Some(tapestry_protocol::MemoryCompression {
                    mode: tapestry_protocol::MemoryCompressionMode::Truncate,
                    trigger_bytes: 10,
                    target_bytes: 20,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(config.validate(&["react"]).is_err());
    }

    #[test]
    fn validate_rejects_unknown_agent_kind() {
        let mut agents = BTreeMap::new();
        agents.insert(
            "coder".to_owned(),
            AgentProfile {
                kind: Some("planner".into()),
                ..Default::default()
            },
        );
        let config = EngineConfig {
            agents,
            ..Default::default()
        };
        let error = config.validate(&["react"]).unwrap_err().to_string();
        assert!(error.contains("planner"));
    }

    #[test]
    fn validate_accepts_default_kind_and_known_kind() {
        let mut agents = BTreeMap::new();
        agents.insert("coder".to_owned(), AgentProfile::default());
        agents.insert(
            "planner_profile".to_owned(),
            AgentProfile {
                kind: Some("planner".into()),
                ..Default::default()
            },
        );
        let config = EngineConfig {
            agents,
            ..Default::default()
        };
        assert!(config.validate(&["react", "planner"]).is_ok());
    }
}
