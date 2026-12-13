use std::sync::Arc;

use super::*;
use crate::error::CoreError;
use crate::store::{EventStore, InMemoryEventStore};
use crate::tool::Tools;
use crate::MockLlm;
use tapestry_protocol::{EventMsg, SessionId, SessionSettings, TurnId};

fn builder(store: Arc<dyn EventStore>, agent: &str) -> SessionBuilder {
    TapestrySession::builder(Arc::new(MockLlm), Arc::new(Tools::new()))
        .event_store(store)
        .agent_namespace(agent)
}

fn settings() -> SessionSettings {
    SessionSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        ..Default::default()
    }
}

#[tokio::test]
async fn child_inherits_identity_without_inheriting_parent_history() {
    let store = Arc::new(InMemoryEventStore::new());
    let session_id = SessionId::new();
    let task_id = TurnId::new();
    let identity = TurnIdentity {
        session_id,
        task_id,
    };
    let (parent, parent_handle, submission) = builder(store.clone(), "parent")
        .start_session(
            Some(session_id),
            Some(task_id),
            settings(),
            "parent secret".into(),
            None,
        )
        .await
        .unwrap();
    let mut events = parent_handle.subscribe(0).await.unwrap();
    events.collect_events_for(submission).await.unwrap();
    assert!(matches!(
        builder(store.clone(), "parent")
            .prepare_session(Some(session_id), None)
            .await,
        Err(CoreError::TurnInProgress)
    ));
    let (child, child_handle, submission) = identity
        .start_child(
            builder(store.clone(), "child"),
            settings(),
            "child message".into(),
            None,
        )
        .await
        .unwrap();
    let mut events = child_handle.subscribe(0).await.unwrap();
    let events = events.collect_events_for(submission).await.unwrap();
    let users: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.msg {
            EventMsg::UserMessage(message) => Some(message.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["child message"]);
    assert!(events
        .iter()
        .filter(|event| event.id == submission)
        .all(|event| event.session_id == session_id && event.turn_id == Some(task_id)));
    drop(child_handle);
    child.join().await.unwrap();
    drop(parent_handle);
    parent.join().await.unwrap();
    assert!(matches!(
        builder(store, "parent")
            .prepare_session(Some(session_id), Some(task_id))
            .await,
        Err(CoreError::DuplicateTask)
    ));
}

#[tokio::test]
async fn identity_can_be_explicitly_propagated_to_spawned_work() {
    let identity = TurnIdentity {
        session_id: SessionId::new(),
        task_id: TurnId::new(),
    };
    let observed = tokio::spawn(identity.scope(async { TurnIdentity::current() }))
        .await
        .unwrap();
    assert_eq!(observed, Some(identity));
    assert_eq!(TurnIdentity::current(), None);
}
