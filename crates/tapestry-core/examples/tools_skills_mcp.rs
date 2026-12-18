//! Offline local tools, a FileSkill, and a stdio MCP tool in one agent turn loop.
use std::{
    io::{self, BufRead, Write},
    sync::Arc,
    time::Duration,
};

use serde_json::{json, Value};
use tapestry_core::{
    AgentEngine, AgentProfile, CoreError, EchoTool, EngineConfig, FileSkill, InMemoryEventStore,
    Llm, McpLifecycle, McpTransport, MockLlm, RmcpServer, TurnRequest,
};
use tapestry_protocol::{EventMsg, ModelRequest, ModelResponse, ToolCallStatus};
use tokio::process::Command;

/// MockLlm already recognizes tool:NAME. Supply the specific arguments needed
/// by the skill tool; this is a deterministic demo, not a provider adapter.
struct DemoModel;

#[async_trait::async_trait]
impl Llm for DemoModel {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, CoreError> {
        let mut response = MockLlm.complete(request).await?;
        for call in &mut response.tool_calls {
            if call.name == "load_skill" {
                call.arguments = json!({"name":"demo"});
            }
        }
        Ok(response)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--mcp-fixture") {
        return serve_fixture();
    }

    let temp = tempfile::tempdir()?;
    let skill = temp.path().join("demo");
    std::fs::create_dir(&skill)?;
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: Local usage example.\n---\nCheck the edge cases.",
    )?;

    let mut worker = Command::new(std::env::current_exe()?);
    worker.arg("--mcp-fixture");
    let mcp = RmcpServer::new("fixture", McpTransport::Stdio(worker))
        .with_lifecycle(McpLifecycle::Initialize)
        .with_timeout(Duration::from_secs(5));
    let engine = AgentEngine::builder(Arc::new(DemoModel))
        .tool(Arc::new(EchoTool))
        .skill(Arc::new(FileSkill::read(&skill)?))
        .mcp_server(Arc::new(mcp))
        .config(EngineConfig {
            defaults: AgentProfile {
                model: Some("mock-model".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .build()
        .await?;

    for (name, expected) in [
        ("echo", "tool:echo"),
        ("load_skill", "Check the edge cases."),
        ("mcp__fixture__greet", "hello from stdio"),
    ] {
        let request = TurnRequest::new(format!("tool:{name}"), Arc::new(InMemoryEventStore::new()));
        let mut turn = engine.start_turn(request).await?;
        let id = turn.submission_id;
        let events = tokio::time::timeout(
            Duration::from_secs(10),
            turn.events().collect_events_for(id),
        )
        .await??;
        assert!(matches!(
            events.last().map(|event| &event.msg),
            Some(EventMsg::TurnComplete(_))
        ));
        let result = events
            .iter()
            .find_map(|event| match &event.msg {
                EventMsg::ToolCallEnd(end) if end.result.tool_name == name => Some(&end.result),
                _ => None,
            })
            .expect("expected tool result in the event stream");
        assert_eq!(result.status, ToolCallStatus::Completed);
        assert!(result.output.contains(expected));
        println!("{name}: {expected}");
        turn.wait().await?;
    }
    Ok(())
}

// Minimal single-tool JSON-RPC fixture, not a production MCP implementation.
// The actual client side above uses Tapestry's RmcpServer and a child process.
fn serve_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let Some(id) = request.get("id") else {
            continue; // notifications do not receive replies
        };
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "1"}
            }),
            Some("tools/list") => json!({
                "tools": [{"name":"greet","description":"Return a local greeting",
                    "inputSchema":{"type":"object","properties":{"input":{"type":"string"}}}}]
            }),
            Some("tools/call") if request["params"]["name"] == "greet" => {
                json!({"content": [{"type":"text","text":"hello from stdio"}]})
            }
            _ => {
                writeln!(
                    output,
                    "{}",
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
                )?;
                output.flush()?;
                continue;
            }
        };
        writeln!(
            output,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"result":result})
        )?;
        output.flush()?;
    }
    Ok(())
}
