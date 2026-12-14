use tapestry_protocol::{ConversationItem, Event};

/// Applies a memory's model-facing projection to conversation items.
///
/// `events` are the ordered request snapshot and `items` initially contain its
/// conversation projection. Implementations are applied in order and may
/// modify items produced by earlier memories.
pub trait Memory: Send + Sync {
    fn apply(&self, events: &[Event], items: &mut Vec<ConversationItem>);
}
