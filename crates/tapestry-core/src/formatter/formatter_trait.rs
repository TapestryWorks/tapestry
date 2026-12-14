//! Format normalized conversation items for the model provider.

use genai::chat::{
    ChatMessage, ContentPart, MessageContent, ToolCall as GenaiToolCall, ToolResponse,
};
use tapestry_protocol::{ConversationItem, Event};

use crate::formatter::prompt::{render_environment_context, render_system_reminder, render_user};
use crate::memory::{HistoryMemory, Memory, PersonalContextMemory};

pub use crate::projection::{event_to_item, ConversationProjection};

/// Formatter for ordered event streams and normalized conversation items.
///
/// The defaults fold events into the current conversation (valid reminders
/// last) and map every item into a genai chat message. Override either stage
/// when a formatter needs custom projection or provider-specific conversion.
pub trait Formatter: Send + Sync {
    /// Fold events into conversation items, repairing unfinished turns.
    fn events_to_items(&self, events: &[Event]) -> Vec<ConversationItem> {
        let mut items = ConversationProjection::fold(events).messages();
        for memory in [&HistoryMemory as &dyn Memory, &PersonalContextMemory] {
            memory.apply(events, &mut items);
        }
        items
    }

    /// Convert conversation items into genai chat messages, in order.
    fn history_items_to_messages(&self, items: &[ConversationItem]) -> Vec<ChatMessage> {
        items.iter().map(history_item_to_message).collect()
    }

    /// Convert an event stream into genai chat messages using the defaults.
    fn format(&self, events: &[Event]) -> Vec<ChatMessage> {
        self.history_items_to_messages(&self.events_to_items(events))
    }
}

pub(crate) fn history_item_to_message(item: &ConversationItem) -> ChatMessage {
    match item {
        ConversationItem::User { name, content } => {
            ChatMessage::user(render_user(name.as_deref(), content))
        }
        ConversationItem::EnvironmentContext(context) => {
            ChatMessage::user(render_environment_context(context))
        }
        ConversationItem::SystemReminder(reminder) => {
            ChatMessage::user(render_system_reminder(reminder))
        }
        ConversationItem::Assistant {
            content,
            tool_calls,
        } => {
            if tool_calls.is_empty() {
                return ChatMessage::assistant(content.clone().unwrap_or_default());
            }
            let mut parts = Vec::new();
            if let Some(text) = content.as_ref().filter(|text| !text.is_empty()) {
                parts.push(ContentPart::Text(text.clone()));
            }
            parts.extend(tool_calls.iter().map(|call| {
                ContentPart::ToolCall(GenaiToolCall {
                    call_id: call.id.as_str().to_string(),
                    fn_name: call.name.clone(),
                    fn_arguments: call.arguments.clone(),
                    thought_signatures: None,
                })
            }));
            ChatMessage::assistant(MessageContent::from_parts(parts))
        }
        ConversationItem::ToolResult(result) => ChatMessage::from(
            ToolResponse::new(result.call_id.as_str().to_string(), result.output.clone())
                .with_fn_name(result.tool_name.clone()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatter::OpenAiFormatter;
    use tapestry_protocol::{
        EnvironmentContext, SystemReminder, ToolCallId, ToolCallStatus, ToolResult,
    };

    fn reminder_item(text: &str) -> ConversationItem {
        ConversationItem::system_reminder(SystemReminder::custom(text))
    }

    fn message_text(message: &ChatMessage) -> String {
        message
            .content
            .first_text()
            .map(str::to_string)
            .or_else(|| {
                message
                    .content
                    .tool_responses()
                    .first()
                    .map(|response| response.content.clone())
            })
            .expect("message has text")
    }

    #[test]
    fn default_message_view_maps_every_item_in_order() {
        let result = ConversationItem::ToolResult(ToolResult {
            call_id: ToolCallId::from("opaque/call"),
            tool_name: "echo".into(),
            output: "result".into(),
            status: ToolCallStatus::Completed,
        });
        let input = vec![
            ConversationItem::user(None, "hello"),
            result,
            ConversationItem::EnvironmentContext(EnvironmentContext::Unavailable),
            reminder_item("first"),
            reminder_item("second"),
        ];
        let before = input.clone();
        let messages = OpenAiFormatter.history_items_to_messages(&input);
        assert_eq!(
            messages.iter().map(message_text).collect::<Vec<_>>(),
            vec![
                "hello".to_string(),
                "result".to_string(),
                render_environment_context(&EnvironmentContext::Unavailable),
                "first".to_string(),
                "second".to_string(),
            ]
        );
        assert_eq!(input, before);
        assert!(OpenAiFormatter.history_items_to_messages(&[]).is_empty());
    }
}
