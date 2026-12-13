use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use caseless::{default_case_fold_str, Caseless};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tapestry_protocol::{Event, EventMsg, SessionId, ToolCall, ToolResult, ToolSpec, TurnId};

use crate::{CoreError, EventStore, Tool};

pub const RECALL_HISTORY_TOOL_NAME: &str = "recall_history";

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 50;
const MAX_QUERY_CHARS: usize = 200;
const EXCERPT_CHARS: usize = 512;
const PAGE_SIZE: usize = 128;

pub(crate) struct RecallHistoryTool {
    store: Arc<dyn EventStore>,
    session: SessionId,
    before: u64,
}

#[derive(Deserialize)]
struct RecallArgs {
    query: String,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct Match {
    role: &'static str,
    log_position: u64,
    turn_id: Option<TurnId>,
    timestamp_ms: u64,
    excerpt: String,
}

impl RecallHistoryTool {
    pub(crate) fn new(store: Arc<dyn EventStore>, session: SessionId, before: u64) -> Self {
        Self {
            store,
            session,
            before,
        }
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Match>, CoreError> {
        let query = default_case_fold_str(query);
        let mut before = self.before;
        let mut matches = Vec::new();
        while before > 1 {
            let page = self
                .store
                .read_before(self.session, before, PAGE_SIZE)
                .await?;
            for event in &page {
                if let Some(found) = history_match(event, &query) {
                    matches.push(found);
                    if matches.len() == limit {
                        return Ok(matches);
                    }
                }
            }
            match page.last() {
                Some(last) => before = last.log_position,
                None => break,
            }
        }
        Ok(matches)
    }
}

fn history_match(event: &Event, query: &str) -> Option<Match> {
    let (role, text): (_, Cow<'_, str>) = match &event.msg {
        EventMsg::UserMessage(message) => ("user", message.content.as_str().into()),
        EventMsg::AssistantMessage(message) => ("assistant", message.content.as_deref()?.into()),
        EventMsg::ToolCallBegin(call) if call.tool_name != RECALL_HISTORY_TOOL_NAME => (
            "tool",
            format!("{} {}", call.tool_name, call.arguments).into(),
        ),
        EventMsg::ToolCallEnd(end) if end.result.tool_name != RECALL_HISTORY_TOOL_NAME => (
            "tool_result",
            format!("{} {}", end.result.tool_name, end.result.output).into(),
        ),
        _ => return None,
    };
    Some(Match {
        role,
        log_position: event.log_position,
        turn_id: event.turn_id,
        timestamp_ms: event.timestamp_ms,
        excerpt: matched_excerpt(&text, query)?,
    })
}

fn matched_excerpt(text: &str, query: &str) -> Option<String> {
    let matched_byte = default_case_fold_str(text).find(query)?;
    // Case folding can change the number of bytes emitted for each character.
    let mut folded_bytes = 0;
    let match_index = text.chars().position(|character| {
        folded_bytes += std::iter::once(character)
            .default_case_fold()
            .map(char::len_utf8)
            .sum::<usize>();
        folded_bytes > matched_byte
    })?;
    let start = match_index.saturating_sub(96);
    let mut characters = text.chars().skip(start);
    let excerpt: String = characters.by_ref().take(EXCERPT_CHARS).collect();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if characters.next().is_some() {
        "…"
    } else {
        ""
    };
    Some(format!("{prefix}{excerpt}{suffix}"))
}

#[async_trait]
impl Tool for RecallHistoryTool {
    fn name(&self) -> &str {
        RECALL_HISTORY_TOOL_NAME
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().into(),
            description: "Find matching user messages, assistant messages, tool calls, and tool results from earlier turns in this conversation. Returns newest matching excerpts first.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive literal text to search for.",
                        "minLength": 1,
                        "maxLength": MAX_QUERY_CHARS
                    },
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT}
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let args: RecallArgs = match serde_json::from_value(call.arguments.clone()) {
            Ok(args) => args,
            Err(error) => return ToolResult::failed(call, format!("invalid arguments: {error}")),
        };
        let query = args.query.trim();
        if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
            return ToolResult::failed(
                call,
                format!("query must contain 1 to {MAX_QUERY_CHARS} characters"),
            );
        }
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return ToolResult::failed(call, format!("limit must be between 1 and {MAX_LIMIT}"));
        }

        match self.search(query, limit).await {
            Ok(matches) => ToolResult::completed(call, json!({ "matches": matches }).to_string()),
            Err(error) => {
                tracing::warn!(%error, "failed to search history");
                ToolResult::failed(call, "could not read conversation history")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tapestry_protocol::{
        SubmissionId, ToolCallId, ToolCallStatus, UserMessageEvent, WarningEvent,
    };

    use super::*;
    use crate::{InMemoryEventStore, NewEvent};

    fn event(msg: EventMsg) -> NewEvent {
        NewEvent {
            id: SubmissionId::new(),
            turn_id: Some(TurnId::new()),
            timestamp_ms: 1,
            msg,
        }
    }

    fn query(arguments: serde_json::Value) -> ToolCall {
        ToolCall::new(ToolCallId::generate(), RECALL_HISTORY_TOOL_NAME, arguments)
    }

    #[tokio::test]
    async fn recall_pages_past_nonmatching_events_and_returns_a_bounded_excerpt() {
        let store = Arc::new(InMemoryEventStore::new());
        let session = SessionId::new();
        let content = format!("{}İSTANBUL{}", "甲".repeat(700), "乙".repeat(700));
        store
            .append(
                session,
                event(EventMsg::UserMessage(UserMessageEvent {
                    content,
                    name: None,
                })),
            )
            .await
            .unwrap();
        for _ in 0..PAGE_SIZE {
            store
                .append(
                    session,
                    event(EventMsg::Warning(WarningEvent {
                        message: "İstanbul".into(),
                    })),
                )
                .await
                .unwrap();
        }
        let recall = RecallHistoryTool::new(store, session, PAGE_SIZE as u64 + 2);
        let result = recall
            .execute(&query(json!({"query": "  İstanbul ", "limit": 1})))
            .await;
        assert_eq!(result.status, ToolCallStatus::Completed);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        let matches = output["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["log_position"], 1);
        let excerpt = matches[0]["excerpt"].as_str().unwrap();
        assert!(excerpt.contains("İSTANBUL"));
        assert_eq!(excerpt.chars().count(), EXCERPT_CHARS + 2);

        let empty = recall.execute(&query(json!({"query": "absent"}))).await;
        assert_eq!(empty.status, ToolCallStatus::Completed);
        assert_eq!(empty.output, r#"{"matches":[]}"#);
    }

    #[tokio::test]
    async fn recall_folds_unicode_case_and_keeps_original_excerpt() {
        let store = Arc::new(InMemoryEventStore::new());
        let session = SessionId::new();
        let content = format!("{} ΟΣ Straße {}", "ﬃ".repeat(700), "乙".repeat(700));
        store
            .append(
                session,
                event(EventMsg::UserMessage(UserMessageEvent {
                    content,
                    name: None,
                })),
            )
            .await
            .unwrap();
        let recall = RecallHistoryTool::new(store, session, 2);
        let result = recall.execute(&query(json!({"query": "οσ STRASSE"}))).await;
        assert_eq!(result.status, ToolCallStatus::Completed);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        let excerpt = output["matches"][0]["excerpt"].as_str().unwrap();
        assert!(excerpt.contains("ΟΣ Straße"));
        assert_eq!(excerpt.chars().count(), EXCERPT_CHARS + 2);
    }

    #[tokio::test]
    async fn invalid_search_inputs_fail() {
        let recall =
            RecallHistoryTool::new(Arc::new(InMemoryEventStore::new()), SessionId::new(), 1);
        for input in [
            json!({}),
            json!({"query": " "}),
            json!({"query": "a".repeat(MAX_QUERY_CHARS + 1)}),
            json!({"query": "ok", "limit": 0}),
            json!({"query": "ok", "limit": MAX_LIMIT + 1}),
        ] {
            assert_eq!(
                recall.execute(&query(input)).await.status,
                ToolCallStatus::Failed
            );
        }
    }
}
