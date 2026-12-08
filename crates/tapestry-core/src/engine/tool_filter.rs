//! Global tool allow/deny lists, matched by name with `*` wildcards.

use serde::Deserialize;

/// Global tool allow/deny lists, matched by name with `*` wildcards (matching
/// any, possibly empty, run of characters; other characters match literally
/// and case-sensitively). An empty allow list means every tool is allowed;
/// when both lists match the same name, deny wins. Patterns are matched
/// independently of what tools actually exist: an allow/deny entry that
/// never matches a registered tool name simply has no observable effect,
/// rather than being rejected.
#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
pub struct ToolFilter {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl ToolFilter {
    /// Whether `name` is allowed by this filter.
    pub fn allows(&self, name: &str) -> bool {
        if self.deny.iter().any(|pattern| matches(pattern, name)) {
            return false;
        }
        self.allow.is_empty() || self.allow.iter().any(|pattern| matches(pattern, name))
    }
}

/// `*`-wildcard match: `*` matches any run of characters (including none);
/// every other character must match literally.
fn matches(pattern: &str, name: &str) -> bool {
    fn backtrack(pattern: &[u8], name: &[u8]) -> bool {
        match pattern.first() {
            None => name.is_empty(),
            Some(b'*') => (0..=name.len()).any(|split| backtrack(&pattern[1..], &name[split..])),
            Some(&byte) => name.first() == Some(&byte) && backtrack(&pattern[1..], &name[1..]),
        }
    }
    backtrack(pattern.as_bytes(), name.as_bytes())
}

/// Whether `name` matches any of `patterns`, with the same `*`-wildcard
/// syntax as [`ToolFilter`]. Unlike [`ToolFilter::allows`], an empty pattern
/// list matches nothing: this is used for an [`super::engine_config::AgentProfile`]'s
/// explicit tool/skill *subset* selection, where "selected nothing" and "no
/// subset specified" (`None`, handled separately by the caller) are distinct.
pub(crate) fn matches_any(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|pattern| matches(pattern, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_denies_an_entire_mcp_server() {
        let filter = ToolFilter {
            allow: Vec::new(),
            deny: vec!["mcp__github__*".into()],
        };
        assert!(!filter.allows("mcp__github__list_issues"));
        assert!(!filter.allows("mcp__github__"));
        assert!(filter.allows("mcp__other__list_issues"));
        assert!(filter.allows("read_file"));
    }

    #[test]
    fn deny_wins_over_allow() {
        let filter = ToolFilter {
            allow: vec!["*".into()],
            deny: vec!["shell".into()],
        };
        assert!(!filter.allows("shell"));
        assert!(filter.allows("read_file"));
        assert!(filter.allows("write_file"));
    }

    #[test]
    fn allow_entries_that_match_no_registered_tool_have_no_other_effect() {
        // An allow pattern that never matches any tool the engine actually
        // registers doesn't broaden what's allowed for any other name; it's
        // simply never consulted for those names.
        let filter = ToolFilter {
            allow: vec!["read_file".into(), "nonexistent".into()],
            deny: Vec::new(),
        };
        assert!(filter.allows("read_file"));
        assert!(!filter.allows("write_file"));
        assert!(!filter.allows("shell"));
    }

    #[test]
    fn empty_allow_list_allows_everything() {
        let filter = ToolFilter::default();
        assert!(filter.allows("anything"));
    }

    #[test]
    fn matching_is_case_sensitive() {
        let filter = ToolFilter {
            allow: vec!["Shell".into()],
            deny: Vec::new(),
        };
        assert!(!filter.allows("shell"));
        assert!(filter.allows("Shell"));
    }

    #[test]
    fn wildcard_matches_empty_suffix() {
        let filter = ToolFilter {
            allow: vec!["mcp__a__*".into()],
            deny: Vec::new(),
        };
        assert!(filter.allows("mcp__a__"));
        assert!(filter.allows("mcp__a__tool"));
        assert!(!filter.allows("mcp__a"));
    }
}
