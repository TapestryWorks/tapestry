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

/// Skill allow/deny lists; same syntax and semantics as [`ToolFilter`],
/// matched against skill names.
pub type SkillFilter = ToolFilter;

impl ToolFilter {
    /// This filter combined with `other`: allow lists and deny lists are each
    /// concatenated (set union). Deny still wins and an empty combined allow
    /// list still allows everything.
    pub fn merged(&self, other: &ToolFilter) -> ToolFilter {
        ToolFilter {
            allow: self.allow.iter().chain(&other.allow).cloned().collect(),
            deny: self.deny.iter().chain(&other.deny).cloned().collect(),
        }
    }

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
    fn merged_unions_allow_and_deny_lists() {
        let outer = ToolFilter {
            allow: vec!["a".into()],
            deny: vec!["x".into()],
        };
        let inner = ToolFilter {
            allow: vec!["b".into(), "x".into()],
            deny: vec!["y".into()],
        };
        let merged = outer.merged(&inner);
        assert_eq!(merged.allow, vec!["a", "b", "x"]);
        assert_eq!(merged.deny, vec!["x", "y"]);
        assert!(merged.allows("a") && merged.allows("b"));
        assert!(!merged.allows("x") && !merged.allows("y") && !merged.allows("c"));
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
