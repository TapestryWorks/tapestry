//! Reopen SQLite and continue the same session ID with a new engine-managed turn.
use std::{path::Path, sync::Arc, time::Duration};

use tapestry_core::{
    AgentEngine, AgentProfile, CoreError, EngineConfig, EventStore, Llm, MockLlm, SqliteEventStore,
    TurnRequest,
};
use tapestry_protocol::{EventMsg, ModelRequest, ModelResponse, SessionId};

/// Verify the completed pre-restart turn is visible to the next model.
struct CheckResumedHistory;

#[async_trait::async_trait]
impl Llm for CheckResumedHistory {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        assert!(request.events.iter().any(|event| matches!(
            &event.msg,
            EventMsg::TurnComplete(done) if done.last_agent_message.as_deref() == Some("Echo: before restart")
        )));
        MockLlm.complete(request).await
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("events.sqlite");
    let session_id = SessionId::new();
    let cursor = run(&path, session_id, 0, "before restart", Arc::new(MockLlm)).await?;
    // The previous run waited for cleanup and dropped its SQLite handle.
    let last = run(
        &path,
        session_id,
        cursor,
        "after restart",
        Arc::new(CheckResumedHistory),
    )
    .await?;
    println!("same session; resumed after cursor {cursor}; new cursor {last}");
    Ok(())
}

async fn run(
    path: &Path,
    session_id: SessionId,
    previous_cursor: u64,
    input: &str,
    model: Arc<dyn Llm>,
) -> Result<u64, Box<dyn std::error::Error>> {
    let store = Arc::new(SqliteEventStore::open(path).await?);
    let engine = AgentEngine::builder(model)
        .config(EngineConfig {
            defaults: AgentProfile {
                model: Some("mock-model".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .build()
        .await?;
    let mut request = TurnRequest::new(input, store.clone());
    request.session_id = Some(session_id);
    request.settings.include_time_context = Some(false);
    let mut turn = engine.start_turn(request).await?;
    assert_eq!(turn.session_id, session_id);
    let id = turn.submission_id;
    let frames = tokio::time::timeout(
        Duration::from_secs(10),
        turn.events().collect_events_for(id),
    )
    .await??;
    assert_eq!(frames[0].log_position, previous_cursor + 1);
    let last = frames.last().expect("expected a terminal event");
    let EventMsg::TurnComplete(done) = &last.msg else {
        panic!("unexpected terminal event: {:?}", last.msg);
    };
    assert_eq!(
        done.last_agent_message.as_deref(),
        Some(format!("Echo: {input}").as_str())
    );
    turn.wait().await?;
    let replay = store.read_after(session_id, previous_cursor).await?;
    assert_eq!(replay, frames);
    println!("{}", done.last_agent_message.as_deref().unwrap());
    Ok(last.log_position)
}
