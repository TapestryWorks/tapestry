use tapestry_adapter_a2a::{A2aAdapter, StreamResponse, TaskState};
use tapestry_core::{AgentEngine, EchoTool, InMemoryEventStore, MockLlm, TurnRequest};
use tapestry_protocol::{EventAdapter, SessionSettings};

#[tokio::test]
async fn mock_tool_turn_maps_the_complete_event_log_to_a2a() {
    let engine = AgentEngine::builder(Arc::new(MockLlm))
        .tool(Arc::new(EchoTool))
        .build()
        .await
        .unwrap();
    let store = std::sync::Arc::new(InMemoryEventStore::new());
    let mut request = TurnRequest::new("please tool:echo now", store);
    request.settings = SessionSettings {
        model: Some("mock-model".into()),
        include_time_context: Some(false),
        ..Default::default()
    };
    let mut execution = engine.start_turn(request).await.unwrap();
    let submission_id = execution.submission_id;
    let log = execution
        .events()
        .collect_events_for(submission_id)
        .await
        .unwrap();
    execution.wait().await.unwrap();
    let mut adapter = A2aAdapter::new();
    let output: Vec<_> = log.iter().flat_map(|event| adapter.adapt(event)).collect();

    assert!(matches!(output.first(), Some(StreamResponse::Task(_))));
    assert!(matches!(
        output.last(),
        Some(StreamResponse::StatusUpdate(status))
            if status.status.state == TaskState::Completed
    ));
    assert!(output[1..output.len() - 1]
        .iter()
        .all(|item| matches!(item, StreamResponse::ArtifactUpdate(_))));
    let artifacts: Vec<_> = output[1..output.len() - 1]
        .iter()
        .map(|item| match item {
            StreamResponse::ArtifactUpdate(update) => update,
            _ => unreachable!(),
        })
        .collect();
    assert!(artifacts.len() >= 2);
    assert!(!artifacts[0].append);
    assert!(artifacts[1..artifacts.len() - 1]
        .iter()
        .all(|update| update.append));
    assert!(!artifacts.last().unwrap().append);
    assert!(artifacts.last().unwrap().last_chunk);
    assert!(output
        .iter()
        .any(|item| matches!(item, StreamResponse::ArtifactUpdate(update)
            if update.last_chunk && update.artifact.parts.iter().any(|part| part.text.contains("echo=")))));
}
use std::sync::Arc;
