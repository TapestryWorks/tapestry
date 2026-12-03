use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tapestry_core::projection::ConversationProjection;
use tapestry_core::store::{EventStore, EventSubscription, InMemoryEventStore, SqliteEventStore};
use tapestry_core::{
    CoreError, MockModelClient, ModelClient, TapestryThread, ThreadHandle, ToolRegistry,
};
use tapestry_protocol::{
    Command, Event, EventMsg, MemoryCompression, MemoryCompressionMode, ModelRequest,
    ModelResponse, SubmissionId, ThreadId, ThreadSettings,
};

#[derive(Default)]
struct RecordingModel {
    requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait::async_trait]
impl ModelClient for RecordingModel {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        let response = MockModelClient.complete(request.clone()).await?;
        self.requests.lock().unwrap().push(request);
        Ok(response)
    }
}

#[tokio::test]
async fn managed_session_restores_compacted_history_in_memory() {
    let memory = Arc::new(InMemoryEventStore::new());
    assert_replay(memory.clone(), async { memory }).await;
}

#[tokio::test]
async fn managed_session_restores_compacted_history_after_sqlite_reopen() {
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
    let session = ThreadId::new();
    let (thread, handle, first_turn) =
        TapestryThread::builder(Arc::new(MockModelClient), Arc::new(ToolRegistry::new()))
            .event_store(writer)
            .start_session(
                Some(session),
                None,
                ThreadSettings {
                    memory_compression: Some(MemoryCompression {
                        mode: MemoryCompressionMode::Truncate,
                        trigger_bytes: 512,
                        target_bytes: 256,
                    }),
                    ..settings()
                },
                "old message ".repeat(100),
                None,
            )
            .await
            .unwrap();

    let mut events = handle.subscribe(0).await.unwrap();
    let mut persisted = completed_turn(&mut events, first_turn).await;
    let compacted = submit_turn(&handle, &mut events, "retained message").await;
    let retained_from = compacted
        .iter()
        .find_map(|event| match &event.msg {
            EventMsg::HistoryCompacted(checkpoint) => Some(checkpoint.retained_from),
            _ => None,
        })
        .expect("the second turn should compact the first turn");
    assert_eq!(retained_from, compacted.first().unwrap().log_position);
    persisted.extend(compacted);
    let last_position = persisted.last().unwrap().log_position;
    let projected = ConversationProjection::fold(&persisted);
    let legacy =
        tapestry_core::formatter::formatter_trait::ConversationProjection::fold(&persisted);
    assert_eq!(projected, legacy);
    assert!(persisted
        .iter()
        .any(|event| tapestry_core::formatter::formatter_trait::event_to_item(event).is_some()));
    drop(events);
    drop(handle);
    thread.join().await.unwrap();

    let reader = open_reader.await;
    let model = Arc::new(RecordingModel::default());
    let (thread, handle, cursor) =
        TapestryThread::builder(model.clone(), Arc::new(ToolRegistry::new()))
            .event_store(reader.clone())
            .prepare_session(Some(session), None)
            .await
            .unwrap();
    assert_eq!(cursor, last_position);
    let mut live = handle.subscribe(cursor).await.unwrap();
    // A fresh compaction could hide a failure to restore the saved checkpoint.
    handle
        .submit(Command::UpdateSettings {
            settings: settings(),
        })
        .await
        .unwrap();
    let resumed = submit_turn(&handle, &mut live, "after restart").await;
    assert_eq!(resumed.first().unwrap().log_position, cursor + 1);
    assert!(resumed.iter().all(|event| event.thread_id == session));
    {
        let requests = model.requests.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("expected one model request after restart");
        };
        assert_eq!(request.events.first().unwrap().log_position, retained_from);
    }

    let restored = reader.read_after(session, 0).await.unwrap();
    assert_eq!(&restored[..persisted.len()], persisted);
    assert_eq!(&restored[persisted.len()..], resumed);

    drop(handle);
    thread.join().await.unwrap();
}

async fn submit_turn(
    handle: &ThreadHandle,
    events: &mut EventSubscription,
    content: &str,
) -> Vec<Event> {
    let submission = handle
        .submit(Command::StartTurn {
            content: content.into(),
            name: None,
            turn_id: None,
        })
        .await
        .unwrap();
    completed_turn(events, submission).await
}

async fn completed_turn(events: &mut EventSubscription, submission: SubmissionId) -> Vec<Event> {
    let events = tokio::time::timeout(
        Duration::from_secs(5),
        events.collect_events_for(submission),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        events.last().unwrap().msg,
        EventMsg::TurnComplete(_)
    ));
    events
}

fn settings() -> ThreadSettings {
    ThreadSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        ..Default::default()
    }
}
