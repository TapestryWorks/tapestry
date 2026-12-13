//! Minimal engine-managed turn using the mock model client.

use std::sync::Arc;

use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, InMemoryEventStore, MockLlm, TurnRequest,
};
use tapestry_protocol::{EventMsg, SessionSettings};

#[tokio::main]
async fn main() {
    let engine = AgentEngine::builder(Arc::new(MockLlm))
        .config(EngineConfig {
            defaults: AgentProfile {
                model: Some("mock-model".into()),
                system_prompt: Some("You are Tapestry.".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .build()
        .await
        .expect("build agent engine");

    let store = Arc::new(InMemoryEventStore::new());
    let mut request = TurnRequest::new("hello tapestry", store);
    request.settings = SessionSettings {
        include_time_context: Some(false),
        ..Default::default()
    };
    let mut execution = engine.start_turn(request).await.expect("start turn");
    let configuration_id = execution.configuration_submission_id;
    execution
        .events()
        .collect_events_for(configuration_id)
        .await
        .expect("configured");

    let submission_id = execution.submission_id;
    for event in execution
        .events()
        .collect_events_for(submission_id)
        .await
        .expect("turn")
    {
        match event.msg {
            EventMsg::AssistantMessageStart(_) => {
                print!("[{}] streaming: ", event.log_position)
            }
            EventMsg::AssistantMessageDelta(delta) => print!("{}", delta.delta),
            EventMsg::AssistantMessage(msg) => {
                println!();
                if let Some(content) = msg.content {
                    println!("[{}] assistant: {content}", event.log_position);
                }
                for call in msg.tool_calls {
                    println!("[{}] tool call: {}", event.log_position, call.name);
                }
            }
            EventMsg::TurnComplete(done) => {
                println!("turn complete ({:?})", done.finish_reason)
            }
            other => println!("[{}] event: {other:?}", event.log_position),
        }
    }
    execution.wait().await.expect("execution cleanup");
}
