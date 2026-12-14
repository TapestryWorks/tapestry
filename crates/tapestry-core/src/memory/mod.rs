//! Model-facing history and personal memory projections.

pub(crate) mod history_memory;
pub mod memory_trait;
pub(crate) mod personal_memory;

pub use history_memory::HistoryMemory;
pub use memory_trait::Memory;
pub use personal_memory::{PersonalContextMemory, EXTRACT_PERSONAL_MEMORY_TOOL_NAME};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConversationProjection, Formatter, OpenAiFormatter};
    use tapestry_protocol::{
        ConversationItem, Event, EventMsg, HistoryCompactedEvent, PersonalMemory,
        PersonalMemoryKind, PersonalMemoryUpdatedEvent, SessionId, SubmissionId, UserMessageEvent,
    };

    fn event(position: u64, msg: EventMsg) -> Event {
        Event {
            id: SubmissionId::new(),
            log_position: position,
            session_id: SessionId::new(),
            turn_id: None,
            timestamp_ms: 0,
            msg,
        }
    }

    fn user(position: u64, name: &str, content: &str) -> Event {
        event(
            position,
            EventMsg::UserMessage(UserMessageEvent {
                name: Some(name.into()),
                content: content.into(),
            }),
        )
    }

    #[test]
    fn memory_trait_composes_history_and_personal_context() {
        let events = vec![
            user(1, "alice", "old message"),
            event(
                2,
                EventMsg::PersonalMemoryUpdated(PersonalMemoryUpdatedEvent {
                    name: Some("alice".into()),
                    memories: vec![PersonalMemory {
                        key: "language".into(),
                        kind: PersonalMemoryKind::Preference,
                        value: "likes Rust".into(),
                        source_log_position: 1,
                    }],
                }),
            ),
            user(3, "alice", "current message"),
            event(
                4,
                EventMsg::HistoryCompacted(HistoryCompactedEvent {
                    retained_from: 3,
                    summary: Some("earlier summary".into()),
                    environment_context: None,
                }),
            ),
        ];
        let mut items = ConversationProjection::fold(&events).messages();
        let memories: [&dyn Memory; 2] = [&HistoryMemory, &PersonalContextMemory];
        for memory in memories {
            memory.apply(&events, &mut items);
        }

        assert_eq!(items, OpenAiFormatter.events_to_items(&events));
        let [ConversationItem::User {
            content: personal, ..
        }, ConversationItem::User {
            content: summary, ..
        }, ConversationItem::User {
            name,
            content: current,
        }] = items.as_slice()
        else {
            panic!("expected personal background, summary, and retained message");
        };
        assert!(personal.contains("likes Rust"));
        assert!(summary.contains("earlier summary"));
        assert_eq!(name.as_deref(), Some("alice"));
        assert_eq!(current, "current message");
    }

    #[test]
    fn memories_leave_unrelated_history_unchanged() {
        let events = vec![
            event(
                1,
                EventMsg::PersonalMemoryUpdated(PersonalMemoryUpdatedEvent {
                    name: Some("alice".into()),
                    memories: vec![PersonalMemory {
                        key: "language".into(),
                        kind: PersonalMemoryKind::Preference,
                        value: "likes Rust".into(),
                        source_log_position: 1,
                    }],
                }),
            ),
            user(2, "bob", "hello"),
        ];
        let expected = ConversationProjection::fold(&events).messages();
        let mut items = expected.clone();
        for memory in [&HistoryMemory as &dyn Memory, &PersonalContextMemory] {
            memory.apply(&events, &mut items);
        }
        assert_eq!(items, expected);
    }
}
