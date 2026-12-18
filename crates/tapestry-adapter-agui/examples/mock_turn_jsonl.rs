//! Convert one real mock-model engine turn to AG-UI JSON Lines on stdout.
use std::{sync::Arc, time::Duration};

use tapestry_adapter_agui::{AguiAdapter, AguiEvent};
use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, InMemoryEventStore, MockLlm, TurnRequest,
};
use tapestry_protocol::EventAdapter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = AgentEngine::builder(Arc::new(MockLlm))
        .config(EngineConfig {
            defaults: AgentProfile {
                model: Some("mock-model".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .build()
        .await?;
    let request = TurnRequest::new("Hello AG-UI", Arc::new(InMemoryEventStore::new()));
    let mut turn = engine.start_turn(request).await?;
    let id = turn.submission_id;
    let events = tokio::time::timeout(
        Duration::from_secs(10),
        turn.events().collect_events_for(id),
    )
    .await??;
    let mut adapter = AguiAdapter::default();
    let mut frames: Vec<_> = events
        .iter()
        .flat_map(|event| adapter.adapt(event))
        .collect();
    frames.extend(adapter.finish());
    assert!(matches!(frames.first(), Some(AguiEvent::RunStarted { .. })));
    assert!(matches!(frames.last(), Some(AguiEvent::RunFinished { .. })));
    for frame in frames {
        println!("{}", serde_json::to_string(&frame)?);
    }
    turn.wait().await?;
    Ok(())
}
