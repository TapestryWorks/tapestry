use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::*;
use crate::engine::{AgentEngine, TurnRequest};
use crate::error::CoreError;
use crate::model::Llm;
use crate::store::{EventStore, InMemoryEventStore};
use async_trait::async_trait;
use tapestry_protocol::{
    EventMsg, ModelRequest, ModelResponse, SessionId, SessionSettings, TurnId,
};
use tokio::sync::Notify;

struct BlockingModel {
    started: Arc<Notify>,
    release: Arc<Notify>,
    released: Arc<AtomicBool>,
}

#[async_trait]
impl Llm for BlockingModel {
    async fn complete(&self, _request: ModelRequest) -> Result<ModelResponse, CoreError> {
        self.started.notify_one();
        if !self.released.load(Ordering::Acquire) {
            let notified = self.release.notified();
            if !self.released.load(Ordering::Acquire) {
                notified.await;
            }
        }
        Ok(ModelResponse {
            content: Some("done".into()),
            tool_calls: Vec::new(),
            usage: Default::default(),
        })
    }
}

fn request(
    store: Arc<dyn EventStore>,
    session_id: SessionId,
    turn_id: TurnId,
    namespace: &str,
    content: &str,
) -> TurnRequest {
    let mut request = TurnRequest::new(content, store);
    request.session_id = Some(session_id);
    request.turn_id = Some(turn_id);
    request.namespace = Some(namespace.into());
    request.settings = SessionSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        ..Default::default()
    };
    request
}

#[tokio::test]
async fn child_inherits_identity_without_inheriting_parent_history() {
    let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let released = Arc::new(AtomicBool::new(false));
    let engine = AgentEngine::builder(Arc::new(BlockingModel {
        started: started.clone(),
        release: release.clone(),
        released: released.clone(),
    }))
    .build()
    .await
    .unwrap();
    let session_id = SessionId::new();
    let task_id = TurnId::new();
    let identity = TurnIdentity {
        session_id,
        task_id,
    };
    let mut parent = engine
        .start_turn(request(
            store.clone(),
            session_id,
            task_id,
            "parent",
            "parent secret",
        ))
        .await
        .unwrap();
    started.notified().await;
    let submission = parent.submission_id;
    assert!(matches!(
        engine
            .start_turn(request(
                store.clone(),
                session_id,
                TurnId::new(),
                "parent",
                "conflicting turn",
            ))
            .await,
        Err(CoreError::TurnInProgress)
    ));
    released.store(true, Ordering::Release);
    release.notify_waiters();
    let events = parent
        .events()
        .collect_events_for(submission)
        .await
        .unwrap();
    parent.wait().await.unwrap();

    let mut child_request = TurnRequest::new("child message", store.clone());
    child_request.settings = SessionSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        ..Default::default()
    };
    let mut child = identity
        .start_child(engine.clone(), child_request, "child")
        .await
        .unwrap();
    let child_submission = child.submission_id;
    let child_events = child
        .events()
        .collect_events_for(child_submission)
        .await
        .unwrap();
    let users: Vec<_> = child_events
        .iter()
        .filter_map(|event| match &event.msg {
            EventMsg::UserMessage(message) => Some(message.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["child message"]);
    assert!(child_events
        .iter()
        .filter(|event| event.id == child_submission)
        .all(|event| event.session_id == session_id && event.turn_id == Some(task_id)));
    child.wait().await.unwrap();

    assert!(matches!(
        engine
            .start_turn(request(
                store,
                session_id,
                task_id,
                "parent",
                "duplicate task",
            ))
            .await,
        Err(CoreError::DuplicateTask)
    ));
    assert!(events.iter().any(|event| event.id == submission));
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
