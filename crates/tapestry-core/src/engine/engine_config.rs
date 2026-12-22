//! Process-level engine configuration: default agent profile, global
//! tool/skill filters and per-name agent profiles.

use std::collections::BTreeMap;

use serde::Deserialize;
use tapestry_protocol::{MemoryCompression, SessionSettings};

use crate::error::CoreError;

use super::tool_filter::{SkillFilter, ToolFilter};

/// Process-level configuration for an [`super::AgentEngine`]: the default
/// agent profile (which also carries the global tool/skill filters), and
/// named agent profiles. Deserializable from YAML; every field defaults to empty/absent.
///
/// Precedence, outer over inner: selected profile > `defaults` > session
/// `UpdateSettings` > built-in values. Settings fields are overridden layer by
/// layer; `tool_filters`/`skill_filters` instead accumulate across the
/// `defaults` and profile layers (allow lists unioned, deny lists unioned).
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
pub struct EngineConfig {
    /// Base profile; a named profile's set fields override it.
    #[serde(default)]
    pub defaults: AgentProfile,
    #[serde(default)]
    pub agents: BTreeMap<String, AgentProfile>,
}

/// A named agent configuration, deserialized from a flat YAML map with two
/// groups of fields:
///
/// - engine fields (`kind`, `tool_filters`, `skill_filters`): consumed by the
///   engine to pick the agent implementation and filter its shared resource
///   pool;
/// - agent fields (everything else): partial [`crate::AgentConfig`] settings,
///   handed over via [`AgentProfile::settings`] and applied with
///   [`crate::AgentConfig::apply_settings`].
///
/// Every field is optional; an unset field falls back to
/// [`EngineConfig::defaults`], then to built-in values.
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentProfile {
    // --- engine fields ---
    /// Name of a registered agent implementation; defaults to `"react"`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Merged with `EngineConfig::defaults.tool_filters`:
    /// allow lists and deny lists are each unioned, deny wins,
    /// and an empty combined allow list allows everything. To select nothing,
    /// use `deny: ["*"]`.
    #[serde(default)]
    pub tool_filters: ToolFilter,
    /// Same semantics as `tool_filters`, matched against skill names.
    #[serde(default)]
    pub skill_filters: SkillFilter,

    // --- agent fields (partial `AgentConfig`) ---
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub max_tool_iterations: Option<u32>,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub include_time_context: Option<bool>,
    #[serde(default)]
    pub memory_compression: Option<MemoryCompression>,
    #[serde(default)]
    pub personal_memory: Option<bool>,
}

impl AgentProfile {
    /// The agent fields of this profile, as a partial [`crate::AgentConfig`] update.
    pub(crate) fn settings(&self) -> SessionSettings {
        SessionSettings {
            model: self.model.clone(),
            system_prompt: self.system_prompt.clone(),
            max_tool_iterations: self.max_tool_iterations,
            agent_name: self.agent_name.clone(),
            include_time_context: self.include_time_context,
            memory_compression: self.memory_compression,
            personal_memory: self.personal_memory,
        }
    }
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
        if let Some(kind) = self.defaults.kind.as_deref() {
            if !known_kinds.contains(&kind) {
                return Err(CoreError::InvalidInput(format!(
                    "engine defaults reference unknown agent implementation `{kind}`"
                )));
            }
        }
        for (name, profile) in &self.agents {
            if profile
                .memory_compression
                .is_some_and(|policy| !policy.is_valid())
            {
                return Err(CoreError::InvalidInput(format!(
                    "agent profile `{name}`: memory compression requires 0 < target_bytes < trigger_bytes"
                )));
            }
            let kind = profile
                .kind
                .as_deref()
                .or(self.defaults.kind.as_deref())
                .unwrap_or("react");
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
  tool_filters:
    allow: ["read_file", "shell"]
    deny: ["mcp__github__*"]
  skill_filters:
    deny: ["internal-*"]
agents:
  coder:
    kind: react
    system_prompt: "You write code."
    tool_filters:
      allow: ["read_file", "write_file"]
    skill_filters:
      allow: ["review"]
"#;
        let config: EngineConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(
            config.defaults.system_prompt.as_deref(),
            Some("You are a helpful assistant.")
        );
        assert_eq!(config.defaults.max_tool_iterations, Some(4));
        assert_eq!(
            config.defaults.tool_filters.allow,
            vec!["read_file", "shell"]
        );
        assert_eq!(config.defaults.tool_filters.deny, vec!["mcp__github__*"]);
        let coder = &config.agents["coder"];
        assert_eq!(coder.kind.as_deref(), Some("react"));
        assert_eq!(coder.system_prompt.as_deref(), Some("You write code."));
        assert_eq!(coder.tool_filters.allow, vec!["read_file", "write_file"]);
        assert_eq!(config.defaults.skill_filters.deny, vec!["internal-*"]);
        assert_eq!(coder.skill_filters.allow, vec!["review"]);
    }

    #[test]
    fn missing_fields_default_to_empty() {
        let config: EngineConfig = serde_yaml_ng::from_str("").unwrap();
        assert_eq!(config, EngineConfig::default());
        assert!(config.agents.is_empty());
        assert!(config.defaults.tool_filters.allow.is_empty());
        assert!(config.defaults.skill_filters.allow.is_empty());
    }

    #[test]
    fn validate_rejects_invalid_memory_compression() {
        let config = EngineConfig {
            defaults: AgentProfile {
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
    fn unknown_profile_field_is_rejected() {
        let yaml = "agents:\n  coder:\n    system_promt: typo\n";
        assert!(serde_yaml_ng::from_str::<EngineConfig>(yaml).is_err());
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
