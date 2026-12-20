//! Use the public sandbox tool set directly, without a model or credentials.

use serde_json::{json, Value};
use tapestry_protocol::{ToolCall, ToolCallId, ToolCallStatus};
use tapestry_sandbox::{Sandbox, WorkspaceAccess};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    let output = temp.path().join("output");
    std::fs::create_dir(&workspace)?;
    std::fs::create_dir(&output)?;
    std::fs::write(workspace.join("input.txt"), "original")?;

    let sandbox = Sandbox::new(&workspace, Some(&output), WorkspaceAccess::ReadOnly).await?;
    let tools = sandbox.tools();

    let steps: [(&str, Value, ToolCallStatus); 5] = [
        (
            "read_file",
            json!({"path": "input.txt"}),
            ToolCallStatus::Completed,
        ),
        (
            "write_file",
            json!({"path": "input.txt", "content": "must not change"}),
            ToolCallStatus::Failed,
        ),
        (
            "write_file",
            json!({"path": "/output/report.txt", "content": "draft"}),
            ToolCallStatus::Completed,
        ),
        (
            "edit_file",
            json!({"path": "/output/report.txt", "old_text": "draft", "new_text": "ready"}),
            ToolCallStatus::Completed,
        ),
        (
            "shell",
            json!({"command": "cat \"$TAPESTRY_OUTPUT/report.txt\""}),
            ToolCallStatus::Completed,
        ),
    ];

    for (name, arguments, expected) in steps {
        let tool = tools.iter().find(|tool| tool.name() == name).expect("tool");
        let result = tool
            .execute(&ToolCall::new(ToolCallId::generate(), name, arguments))
            .await;
        assert_eq!(result.status, expected, "{name}: {}", result.output);
        if name == "read_file" {
            assert_eq!(result.output, "original");
        } else if name == "shell" {
            let output: Value = serde_json::from_str(&result.output)?;
            assert_eq!(output["stdout"], "ready");
        }
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("input.txt"))?,
        "original"
    );
    assert_eq!(std::fs::read_to_string(output.join("report.txt"))?, "ready");
    println!("Read-only workspace preserved; /output/report.txt contains ready.");
    Ok(())
}
