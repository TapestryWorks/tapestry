use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tapestry_core::projection::ConversationProjection;
use tapestry_core::store::{EventStore, InMemoryEventStore, SqliteEventStore};
use tapestry_core::{AgentEngine, CoreError, Llm, MockLlm, TurnRequest};
use tapestry_protocol::{
    Event, EventMsg, MemoryCompression, MemoryCompressionMode, ModelRequest, ModelResponse,
    SessionId, SessionSettings,
};

#[derive(Default)]
struct RecordingModel {
    requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait::async_trait]
impl Llm for RecordingModel {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        let response = MockLlm.complete(request.clone()).await?;
        self.requests.lock().unwrap().push(request);
        Ok(response)
    }
}

#[tokio::test]
async fn managed_execution_restores_compacted_history_in_memory() {
    let memory = Arc::new(InMemoryEventStore::new());
    assert_replay(memory.clone(), async { memory }).await;
}

#[tokio::test]
async fn managed_execution_restores_compacted_history_after_sqlite_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let sqlite = Arc::new(SqliteEventStore::open(&path).await.unwrap());
    assert_replay(sqlite, async {
        Arc::new(SqliteEventStore::open(&path).await.unwrap())
    })
    .await;
}

async fn assert_replay<S: EventStore + 'static>(
    writer: Arc<S>,
    open_reader: impl Future<Output = Arc<S>>,
) {
    let session_id = SessionId::new();
    let store: Arc<dyn EventStore> = writer.clone();
    let engine = AgentEngine::builder(Arc::new(MockLlm))
        .build()
        .await
        .unwrap();
    let mut persisted = start_turn(
        &engine,
        store.clone(),
        session_id,
        settings_with_compression(),
        "old message ".repeat(100),
    )
    .await;
    let compacted = start_turn(
        &engine,
        store.clone(),
        session_id,
        settings_with_compression(),
        "retained message".into(),
    )
    .await;
    let retained_from = compacted
        .iter()
        .find_map(|event| match &event.msg {
            EventMsg::HistoryCompacted(checkpoint) => Some(checkpoint.retained_from),
            _ => None,
        })
        .expect("the second turn should compact the first turn");
    let first_turn_event = compacted
        .iter()
        .find(|event| event.turn_id.is_some())
        .expect("turn should have events");
    assert_eq!(retained_from, first_turn_event.log_position);
    persisted.extend(compacted);
    let last_position = persisted.last().unwrap().log_position;
    let projected = ConversationProjection::fold(&persisted);
    let legacy =
        tapestry_core::formatter::formatter_trait::ConversationProjection::fold(&persisted);
    assert_eq!(projected, legacy);
    assert!(persisted
        .iter()
        .any(|event| tapestry_core::formatter::formatter_trait::event_to_item(event).is_some()));

    let reader = open_reader.await;
    let store: Arc<dyn EventStore> = reader.clone();
    let model = Arc::new(RecordingModel::default());
    let engine = AgentEngine::builder(model.clone()).build().await.unwrap();
    let resumed = start_turn(
        &engine,
        store.clone(),
        session_id,
        settings(),
        "after restart".into(),
    )
    .await;
    assert_eq!(resumed.first().unwrap().log_position, last_position + 1);
    assert!(resumed.iter().all(|event| event.session_id == session_id));
    {
        let requests = model.requests.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("expected one model request after restart");
        };
        assert_eq!(request.events.first().unwrap().log_position, retained_from);
    }

    let restored = reader.read_after(session_id, 0).await.unwrap();
    assert_eq!(&restored[..persisted.len()], persisted);
    assert_eq!(&restored[persisted.len()..], resumed);
}

async fn start_turn(
    engine: &Arc<AgentEngine>,
    store: Arc<dyn EventStore>,
    session_id: SessionId,
    settings: SessionSettings,
    content: String,
) -> Vec<Event> {
    let before = store
        .read_after(session_id, 0)
        .await
        .unwrap()
        .last()
        .map_or(0, |event| event.log_position);
    let mut request = TurnRequest::new(content, store.clone());
    request.session_id = Some(session_id);
    request.settings = settings;
    let mut execution = engine.start_turn(request).await.unwrap();
    let submission_id = execution.submission_id;
    tokio::time::timeout(
        Duration::from_secs(5),
        execution.events().collect_events_for(submission_id),
    )
    .await
    .unwrap()
    .unwrap();
    execution.wait().await.unwrap();
    let events = store.read_after(session_id, before).await.unwrap();
    assert!(matches!(
        events.last().unwrap().msg,
        EventMsg::TurnComplete(_)
    ));
    events
}

fn settings_with_compression() -> SessionSettings {
    SessionSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        memory_compression: Some(MemoryCompression {
            mode: MemoryCompressionMode::Truncate,
            trigger_bytes: 512,
            target_bytes: 256,
        }),
        ..Default::default()
    }
}

fn settings() -> SessionSettings {
    SessionSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        ..Default::default()
    }
}
