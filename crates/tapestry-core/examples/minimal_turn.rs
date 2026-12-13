//! Minimal end-to-end turn using the mock model client, driven through
//! `AgentEngine`: a process-level resource pool (LLM, tools, skills, named
//! agent implementations) with a hot-reloadable `EngineConfig`. This is the
//! recommended way to configure tool filtering, agent profiles and hot
//! reload; `TapestrySession::spawn`/`SessionBuilder` still work directly for
//! simpler, fixed-configuration cases.

use std::sync::Arc;

use tapestry_core::{AgentEngine, AgentProfile, EchoTool, EngineConfig, MockLlm};
use tapestry_protocol::{Command, EventMsg, SessionSettings};

#[tokio::main]
async fn main() {
    let engine = AgentEngine::builder(Arc::new(MockLlm))
        .tool(Arc::new(EchoTool))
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

    // No profile selected: the session sees the engine's whole tool pool and
    // global defaults.
    let (_session, handle) = engine
        .session_builder(None)
        .expect("session builder")
        .spawn();

    // The engine's defaults already set `model` and `system_prompt`, so an
    // empty settings update is enough to complete the gating `UpdateSettings`
    // and record `SessionConfigured`.
    let config_id = handle
        .submit(Command::UpdateSettings {
            settings: SessionSettings::default(),
        })
        .await
        .expect("configure");

    // Every session records into an event log; subscribe from the beginning.
    let mut events = handle.subscribe(0).await.expect("subscribe");
    events
        .collect_events_for(config_id)
        .await
        .expect("configured");

    let turn_id = handle
        .submit(Command::StartTurn {
            content: "hello tapestry".into(),
            name: None,
            turn_id: None,
        })
        .await
        .expect("start turn");

    for event in events.collect_events_for(turn_id).await.expect("turn") {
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
}
