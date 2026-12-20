use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tapestry_core::Tool;
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};

use crate::{process::LIMIT, Sandbox};

const FILE_HELPER: &str = include_str!("files.py");

#[derive(Clone, Copy)]
enum Kind {
    Shell,
    Read,
    Write,
    Edit,
}

struct SandboxedTool {
    kind: Kind,
    sandbox: Sandbox,
}

pub(crate) fn make_tools(sandbox: Sandbox) -> Vec<Arc<dyn Tool>> {
    [Kind::Shell, Kind::Read, Kind::Write, Kind::Edit]
        .into_iter()
        .map(|kind| {
            Arc::new(SandboxedTool {
                kind,
                sandbox: sandbox.clone(),
            }) as Arc<dyn Tool>
        })
        .collect()
}

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    timeout_ms: Option<u64>,
}

fn file_path(path: &str, has_output: bool) -> Result<(&str, Vec<&str>), String> {
    if path.is_empty() || path.contains('\0') {
        return Err("path must name a file within the task mount".into());
    }
    let path = Path::new(path);
    let (root, path) = if path.is_absolute() {
        if let Ok(path) = path.strip_prefix("/workspace") {
            ("/workspace", path)
        } else if let Ok(path) = path.strip_prefix("/output") {
            if !has_output {
                return Err("this task has no output mount".into());
            }
            ("/output", path)
        } else {
            return Err("only /workspace and /output are allowed".into());
        }
    } else {
        ("/workspace", path)
    };
    let parts: Vec<_> = path
        .components()
        .filter_map(|p| match p {
            Component::CurDir => None,
            Component::Normal(p) => Some(p.to_str().ok_or("invalid UTF-8 path")),
            _ => Some(Err("path traversal is not allowed")),
        })
        .collect::<Result<_, _>>()?;
    if parts.is_empty() {
        return Err("path must name a file".into());
    }
    Ok((root, parts))
}

fn file_input(
    kind: Kind,
    args: &Value,
    has_output: bool,
    map_root: impl FnOnce(&str) -> String,
) -> Result<Vec<u8>, String> {
    let path = string(args, "path")?;
    if path.len() > 4096 {
        return Err("path is too long".into());
    }
    let (root, parts) = file_path(path, has_output)?;
    let mut request = json!({"action": match kind {
        Kind::Read => "read",
        Kind::Write => "write",
        Kind::Edit => "edit",
        Kind::Shell => unreachable!(),
    }, "root": map_root(root), "parts": parts, "limit": LIMIT});
    match kind {
        Kind::Write => request["content"] = json!(string(args, "content")?),
        Kind::Edit => {
            let old = string(args, "old_text")?;
            if old.is_empty() {
                return Err("old_text must not be empty".into());
            }
            request["old_text"] = json!(old);
            request["new_text"] = json!(string(args, "new_text")?);
        }
        _ => {}
    }
    serde_json::to_vec(&request).map_err(|e| e.to_string())
}

fn string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    let value = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} must be a string"))?;
    if value.len() > LIMIT {
        return Err(format!("{key} exceeds 1 MiB"));
    }
    Ok(value)
}

#[async_trait]
impl Tool for SandboxedTool {
    fn name(&self) -> &str {
        match self.kind {
            Kind::Shell => "shell",
            Kind::Read => "read_file",
            Kind::Write => "write_file",
            Kind::Edit => "edit_file",
        }
    }

    fn spec(&self) -> ToolSpec {
        let (description, properties, required) = match self.kind {
            Kind::Shell => ("Run a command in the task sandbox; no external networking.", json!({
                "command": {"type":"string", "minLength":1},
                "timeout_ms": {"type":"integer", "minimum":1, "maximum":300000}
            }), vec!["command"]),
            Kind::Read => ("Read a UTF-8 file (up to 1 MiB). Use a workspace-relative path, /workspace, or /output.", json!({"path":{"type":"string","minLength":1}}), vec!["path"]),
            Kind::Write => ("Write a UTF-8 file atomically inside a writable task mount.", json!({"path":{"type":"string","minLength":1},"content":{"type":"string"}}), vec!["path","content"]),
            Kind::Edit => ("Atomically replace exactly one occurrence of old_text in a UTF-8 file. Fails for zero or multiple matches.", json!({
                "path":{"type":"string","minLength":1},"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"}
            }), vec!["path","old_text","new_text"]),
        };
        ToolSpec {
            name: self.name().into(),
            description: description.into(),
            parameters: json!({"type":"object","properties":properties,"required":required}),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        match self.run(&call.arguments).await {
            Ok((true, output)) => ToolResult::completed(call, output),
            Ok((false, output)) | Err(output) => ToolResult::failed(call, output),
        }
    }
}

impl SandboxedTool {
    async fn run(&self, args: &Value) -> Result<(bool, String), String> {
        let _guard = self.sandbox.calls.lock().await;
        if matches!(self.kind, Kind::Shell) {
            let args: ShellArgs =
                serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
            if args.command.trim().is_empty() || args.command.len() > 64 * 1024 {
                return Err("command must be nonempty and within 64 KiB".into());
            }
            let timeout = args.timeout_ms.unwrap_or(30_000);
            if !(1..=300_000).contains(&timeout) {
                return Err("timeout_ms must be within 1..=300000".into());
            }
            let out = self
                .sandbox
                .run(
                    &["/bin/sh", "-c", &args.command],
                    None,
                    Duration::from_millis(timeout),
                )
                .await
                .map_err(|e| e.to_string())?;
            return Ok((out.success, json!({
                "exit_code": out.code, "stdout": String::from_utf8_lossy(&out.stdout),
                "stderr": out.stderr, "stdout_truncated": out.stdout_truncated, "stderr_truncated": out.stderr_truncated,
            }).to_string()));
        }
        let request = file_input(self.kind, args, self.sandbox.output.is_some(), |root| {
            self.sandbox.file_root(root)
        })?;
        let python = self
            .sandbox
            .python3()
            .to_str()
            .ok_or("Python executable path is not UTF-8")?;
        let out = self
            .sandbox
            .run(
                &[python, "-I", "-S", "-c", FILE_HELPER],
                Some(request),
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        if !out.success {
            return Err(out.stderr);
        }
        if out.stdout_truncated {
            return Err("file result exceeds 1 MiB".into());
        }
        Ok((
            true,
            String::from_utf8(out.stdout).map_err(|_| "file is not UTF-8")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_paths_are_mount_relative_and_reject_traversal() {
        assert_eq!(
            file_path("src/lib.rs", false).unwrap(),
            ("/workspace", vec!["src", "lib.rs"])
        );
        assert_eq!(
            file_path("/output/report.txt", true).unwrap(),
            ("/output", vec!["report.txt"])
        );
        for bad in [
            "",
            "/",
            ".",
            "/etc/passwd",
            "/workspace/../output/a",
            "a/../../x",
            "/output/a",
            "/workspace",
        ] {
            assert!(file_path(bad, false).is_err(), "{bad}");
        }
        assert!(file_input(
            Kind::Edit,
            &json!({"path":"a", "old_text":"", "new_text":"a"}),
            false,
            str::to_owned,
        )
        .is_err());
    }
}
