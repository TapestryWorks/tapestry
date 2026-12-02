use std::sync::Arc;
use std::time::Duration;

use tapestry_core::projection::ConversationProjection;
use tapestry_core::store::{EventStore, InMemoryEventStore, SqliteEventStore};
use tapestry_core::{MockModelClient, TapestryThread, ToolRegistry};
use tapestry_protocol::{Command, EventMsg, ThreadId, ThreadSettings};

#[tokio::test]
async fn public_thread_api_replays_history_across_store_adapters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let memory = Arc::new(InMemoryEventStore::new());
    let sqlite = Arc::new(SqliteEventStore::open(&path).await.unwrap());

    assert_replay(memory.clone(), memory).await;
    assert_replay(
        sqlite,
        Arc::new(SqliteEventStore::open(&path).await.unwrap()),
    )
    .await;
}

async fn assert_replay(writer: Arc<dyn EventStore>, reader: Arc<dyn EventStore>) {
    let session = ThreadId::new();
    let builder =
        || TapestryThread::builder(Arc::new(MockModelClient), Arc::new(ToolRegistry::new()));
    let (thread, handle, first_turn) = builder()
        .event_store(writer)
        .start_session(
            Some(session),
            None,
            settings(),
            "first message".into(),
            None,
        )
        .await
        .unwrap();

    let mut events = handle.subscribe(0).await.unwrap();
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        events.collect_events_for(first_turn),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        first.last().unwrap().msg,
        EventMsg::TurnComplete(_)
    ));
    let last_position = first.last().unwrap().log_position;
    let projected = ConversationProjection::fold(&first);
    let legacy = tapestry_core::formatter::formatter_trait::ConversationProjection::fold(&first);
    assert_eq!(projected, legacy);
    assert!(first
        .iter()
        .any(|event| tapestry_core::formatter::formatter_trait::event_to_item(event).is_some()));
    drop(events);
    drop(handle);
    thread.join().await.unwrap();

    let (thread, handle, cursor) = builder()
        .event_store(reader.clone())
        .prepare_session(Some(session), None)
        .await
        .unwrap();
    assert_eq!(cursor, last_position);
    let mut live = handle.subscribe(cursor).await.unwrap();
    handle
        .submit(Command::UpdateSettings {
            settings: settings(),
        })
        .await
        .unwrap();
    let second_turn = handle
        .submit(Command::StartTurn {
            content: "second message".into(),
            name: None,
            turn_id: None,
        })
        .await
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), live.collect_events_for(second_turn))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        second.last().unwrap().msg,
        EventMsg::TurnComplete(_)
    ));
    assert_eq!(second.first().unwrap().log_position, cursor + 1);
    assert!(second.iter().all(|event| event.thread_id == session));

    let restored = reader.read_after(session, 0).await.unwrap();
    assert_eq!(&restored[..first.len()], first);
    assert_eq!(&restored[first.len()..], second);

    drop(handle);
    thread.join().await.unwrap();
}

fn settings() -> ThreadSettings {
    ThreadSettings {
        model: Some("mock-model".into()),
        ..Default::default()
    }
}
