//! Run the mock fixture without credentials:
//! cargo run -p tapestry-agent-codex --example external_loop
//! Or explicitly supply an absolute Codex path, workspace and prompt (real, read-only).
use std::{path::PathBuf, sync::Arc};
use tapestry_agent_codex::CodexAgent;
use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, InMemoryEventStore, MockLlm, TurnRequest,
};
use tapestry_protocol::EventMsg;
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let temp = tempfile::tempdir()?;
    let (program, cwd, prompts) = match args.as_slice() {
        [] => (
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_app_server.py"),
            temp.path().to_owned(),
            vec!["first".to_owned(), "second".to_owned()],
        ),
        [program, cwd, prompt] => (
            PathBuf::from(program),
            PathBuf::from(cwd),
            vec![prompt.to_owned()],
        ),
        _ => return Err("usage: external_loop [ABSOLUTE_CODEX ABSOLUTE_CWD PROMPT]".into()),
    };
    let backend = CodexAgent::new(program, cwd, "example-installation")?;
    let engine = AgentEngine::builder(Arc::new(MockLlm))
        .external_agent_kind("codex", Arc::new(backend))
        .config(EngineConfig {
            agents: [(
                "coding".into(),
                AgentProfile {
                    kind: Some("codex".into()),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        })
        .build()
        .await?;
    let store = Arc::new(InMemoryEventStore::new());
    let mut session = None;
    for prompt in prompts {
        let mut request = TurnRequest::new(prompt, store.clone());
        request.profile = Some("coding".into());
        request.session_id = session;
        let mut execution = engine.start_turn(request).await?;
        session = Some(execution.session_id);
        let id = execution.submission_id;
        for event in execution.events().collect_events_for(id).await? {
            match event.msg {
                EventMsg::AssistantMessage(message) => {
                    if let Some(text) = message.content {
                        println!("assistant: {text}");
                    }
                }
                EventMsg::ToolCallBegin(tool) => println!("external action: {}", tool.tool_name),
                EventMsg::TurnComplete(_) => println!("completed"),
                EventMsg::TurnAborted(_) => println!("interrupted"),
                _ => {}
            }
        }
        execution.wait().await?;
    }
    Ok(())
}
