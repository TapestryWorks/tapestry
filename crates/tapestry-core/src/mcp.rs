//! Register tools from external Model Context Protocol servers.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rmcp::model::{CallToolRequestParams, CallToolResult, ProtocolVersion};
use rmcp::service::RunningService;
use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::RoleClient;
use serde_json::Value;
use tapestry_protocol::{ToolCall, ToolResult, ToolSpec};
use tokio::process::Command;
use tokio::time::timeout;
use url::Url;

use crate::{CoreError, Tool, ToolRegistry};

/// Transport for a server explicitly configured by the application.
pub enum McpTransport {
    /// Launch a local executable and communicate over stdin and stdout.
    Stdio(Command),
    /// Connect to an HTTP(S) MCP endpoint. Bearer authentication requires HTTPS.
    StreamableHttp {
        url: String,
        bearer_token: Option<String>,
    },
}

/// Handshake to use when connecting to an MCP server.
#[derive(Clone, Copy, Debug, Default)]
pub enum McpLifecycle {
    /// Probe with server/discover and fall back to initialize for older servers.
    #[default]
    Auto,
    /// Start directly with the initialization handshake.
    Initialize,
    /// Use the stateless server/discover handshake.
    Discover,
}

impl McpLifecycle {
    fn client_mode(self) -> ClientLifecycleMode {
        match self {
            Self::Auto => ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
            Self::Initialize => ClientLifecycleMode::Initialize,
            Self::Discover => ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        }
    }
}

/// Settings for connecting to one MCP server and discovering its tools.
pub struct McpServerConfig {
    /// Namespace of the server in the registry. Use 1–32 ASCII letters, digits,
    /// hyphens or underscores.
    pub name: String,
    pub transport: McpTransport,
    pub lifecycle: McpLifecycle,
    /// Deadline for connection and discovery together, and for each tool call.
    pub timeout: Duration,
}

impl McpServerConfig {
    pub fn new(name: impl Into<String>, transport: McpTransport) -> Self {
        Self {
            name: name.into(),
            transport,
            lifecycle: McpLifecycle::default(),
            timeout: Duration::from_secs(30),
        }
    }
}

impl ToolRegistry {
    /// Discover and register tools before sharing the registry with an agent.
    ///
    /// Returns the registered names in sorted order. A connection, discovery or
    /// naming failure leaves the registry intact. The tools share the connection
    /// and release it when the last tool handle is dropped.
    pub async fn register_mcp_server(
        &mut self,
        config: McpServerConfig,
    ) -> Result<Vec<String>, CoreError> {
        if config.name.is_empty()
            || config.name.len() > 32
            || !config.name.chars().all(is_name_char)
            || config.timeout.is_zero()
        {
            return Err(CoreError::InvalidInput(
                "MCP servers require a 1–32 character ASCII name (letters, digits, hyphens or underscores) and a positive timeout".into(),
            ));
        }

        let server = &config.name;
        let (client, discovered) = timeout(
            config.timeout,
            connect_and_list(config.transport, config.lifecycle.client_mode()),
        )
        .await
        .map_err(|_| CoreError::Tool(format!("MCP server {server}: setup timed out")))?
        .map_err(|error| CoreError::Tool(format!("MCP server {server}: {error}")))?;
        let client = Arc::new(client);
        let mut names = HashSet::with_capacity(discovered.len());
        let mut tools = Vec::with_capacity(discovered.len());
        for tool in discovered {
            let name = qualified_name(server, &tool.name);
            if !names.insert(name.clone()) || self.get(&name).is_some() {
                return Err(CoreError::Tool(format!(
                    "MCP server {server}: tool name {name} is already registered"
                )));
            }
            tools.push(Arc::new(McpTool {
                client: client.clone(),
                remote_name: tool.name.into_owned(),
                spec: ToolSpec {
                    name,
                    description: tool.description.unwrap_or_default().into_owned(),
                    parameters: Value::Object((*tool.input_schema).clone()),
                },
                timeout: config.timeout,
            }));
        }
        for tool in tools {
            self.register(tool);
        }
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort_unstable();
        Ok(names)
    }
}

type McpClient = RunningService<RoleClient, ()>;

async fn connect_and_list(
    transport: McpTransport,
    lifecycle: ClientLifecycleMode,
) -> Result<(McpClient, Vec<rmcp::model::Tool>), String> {
    let client = match transport {
        McpTransport::Stdio(command) => {
            let transport = TokioChildProcess::new(command)
                .map_err(|error| format!("failed to launch stdio server: {error}"))?;
            ().serve_with_lifecycle(transport, lifecycle).await
        }
        McpTransport::StreamableHttp { url, bearer_token } => {
            let url = Url::parse(&url).map_err(|_| "invalid MCP endpoint URL".to_string())?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(
                    "MCP endpoint must be an HTTP(S) URL without userinfo or a fragment".into(),
                );
            }

            let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                .reinit_on_expired_session(true);
            let mut client = reqwest::Client::builder();
            if let Some(token) = bearer_token {
                if url.scheme() != "https" {
                    return Err("MCP bearer authentication requires HTTPS".into());
                }
                config = config.auth_header(token);
                client = client.https_only(true);
            }
            let client = client
                .build()
                .map_err(|error| format!("failed to build HTTP client: {error}"))?;
            ().serve_with_lifecycle(
                StreamableHttpClientTransport::with_client(client, config),
                lifecycle,
            )
            .await
        }
    }
    .map_err(|error| format!("initialization failed: {error}"))?;

    let tools = if client
        .peer_info()
        .is_some_and(|info| info.capabilities.tools.is_some())
    {
        client
            .list_all_tools()
            .await
            .map_err(|error| format!("tool discovery failed: {error}"))?
    } else {
        Vec::new()
    };
    Ok((client, tools))
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

/// Keep model-facing names compatible with providers that limit function
/// names to 64 ASCII characters. Calls still use the original server name.
fn qualified_name(server: &str, tool: &str) -> String {
    let mut name = format!("mcp__{server}__");
    name.extend(
        tool.chars()
            .take(64 - name.len())
            .map(|ch| if is_name_char(ch) { ch } else { '_' }),
    );
    name
}

struct McpTool {
    client: Arc<McpClient>,
    remote_name: String,
    spec: ToolSpec,
    timeout: Duration,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn requires_call_description(&self) -> bool {
        false
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let mut params = CallToolRequestParams::new(self.remote_name.clone());
        match &call.arguments {
            Value::Object(arguments) => params = params.with_arguments(arguments.clone()),
            Value::Null => {}
            _ => return ToolResult::failed(call, "MCP tool arguments must be a JSON object"),
        }
        match timeout(self.timeout, self.client.call_tool(params)).await {
            Ok(Ok(result)) => tool_result(call, result),
            Ok(Err(error)) => ToolResult::failed(call, format!("MCP tool call failed: {error}")),
            Err(_) => ToolResult::failed(call, "MCP tool call timed out"),
        }
    }
}

fn tool_result(call: &ToolCall, result: CallToolResult) -> ToolResult {
    let output = if result.structured_content.is_none() {
        result
            .content
            .iter()
            .map(|block| block.as_text().map(|text| text.text.as_str()))
            .collect::<Option<Vec<_>>>()
            .map(|texts| texts.join("\n"))
    } else {
        None
    };
    let output = match output {
        Some(text) => text,
        None => match serde_json::to_string(&result) {
            Ok(json) => json,
            Err(error) => {
                return ToolResult::failed(call, format!("Invalid MCP tool result: {error}"))
            }
        },
    };
    if result.is_error == Some(true) {
        ToolResult::failed(call, output)
    } else {
        ToolResult::completed(call, output)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;
    use tapestry_protocol::{Command as AgentCommand, EventMsg, ThreadSettings, ToolCallStatus};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    #[cfg(unix)]
    use crate::EchoTool;
    use crate::{MockModelClient, TapestryThread};

    async fn read_http_request(socket: &mut TcpStream) -> (String, HashMap<String, String>, Value) {
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        let request_line = line.trim_end().to_owned();
        let mut headers = HashMap::new();
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let length = headers
            .get("content-length")
            .map_or(0, |length| length.parse().unwrap());
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.unwrap();
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (request_line, headers, body)
    }

    async fn respond_http(
        socket: &mut TcpStream,
        status: &str,
        session: Option<&str>,
        body: Option<Value>,
    ) {
        let session_header =
            session.map_or_else(String::new, |id| format!("Mcp-Session-Id: {id}\r\n"));
        let body = body.map_or_else(String::new, |body| body.to_string());
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{session_header}Connection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn bearer_authentication_rejects_http_before_connecting() {
        let mut registry = ToolRegistry::new();
        let error = registry
            .register_mcp_server(McpServerConfig::new(
                "remote",
                McpTransport::StreamableHttp {
                    url: "http://127.0.0.1:1/mcp".into(),
                    bearer_token: Some("test-token".into()),
                },
            ))
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("MCP bearer authentication requires HTTPS"));
        assert!(registry.specs().is_empty());
    }

    #[tokio::test]
    async fn http_tools_recover_after_a_legacy_session_expires() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut posts = [
                ("initialize", None),
                ("notifications/initialized", Some("first")),
                ("tools/list", Some("first")),
                ("tools/call", Some("first")),
                ("initialize", None),
                ("notifications/initialized", Some("second")),
                ("tools/call", Some("second")),
                ("tools/call", Some("second")),
            ]
            .into_iter()
            .enumerate()
            .peekable();
            while posts.peek().is_some() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (request_line, headers, request) = read_http_request(&mut socket).await;
                match request_line.as_str() {
                    "GET /mcp HTTP/1.1" => {
                        respond_http(&mut socket, "405 Method Not Allowed", None, None).await;
                        continue;
                    }
                    "DELETE /mcp HTTP/1.1" => {
                        respond_http(&mut socket, "204 No Content", None, None).await;
                        continue;
                    }
                    "POST /mcp HTTP/1.1" => {}
                    _ => panic!("Unexpected HTTP request: {request_line}"),
                }
                let (index, (method, session)) = posts.next().unwrap();
                assert_eq!(request["method"], method);
                assert_eq!(headers.get("mcp-session-id").map(String::as_str), session);
                let (result, session_header) = match method {
                    "initialize" => (
                        json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "fixture", "version": "1"},
                        }),
                        Some(if index == 0 { "first" } else { "second" }),
                    ),
                    "notifications/initialized" => {
                        respond_http(&mut socket, "202 Accepted", None, None).await;
                        continue;
                    }
                    "tools/list" => (
                        json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
                        None,
                    ),
                    "tools/call" if session == Some("first") => {
                        respond_http(&mut socket, "404 Not Found", None, None).await;
                        continue;
                    }
                    "tools/call" => {
                        assert_eq!(request["params"]["name"], "echo");
                        let input = &request["params"]["arguments"]["input"];
                        assert_eq!(input, if index == 6 { "retry" } else { "next" });
                        (json!({"content": [{"type": "text", "text": input}]}), None)
                    }
                    _ => unreachable!(),
                };
                let body = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                respond_http(&mut socket, "200 OK", session_header, Some(body)).await;
            }
        });

        let mut registry = ToolRegistry::new();
        registry
            .register_mcp_server(McpServerConfig {
                lifecycle: McpLifecycle::Initialize,
                timeout: Duration::from_secs(5),
                ..McpServerConfig::new(
                    "remote",
                    McpTransport::StreamableHttp {
                        url,
                        bearer_token: None,
                    },
                )
            })
            .await
            .unwrap();
        let name = "mcp__remote__echo";
        let tool = registry.get(name).unwrap();
        for input in ["retry", "next"] {
            let call = ToolCall::new(input.into(), name, json!({"input": input}));
            let result = tool.execute(&call).await;
            assert_eq!(
                result.status,
                ToolCallStatus::Completed,
                "{}",
                result.output
            );
            assert_eq!(result.output, input);
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_tools_are_discovered_and_executed_in_an_agent_turn() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (request_line, headers, request) = read_http_request(&mut socket).await;
                assert_eq!(request_line, "POST /mcp HTTP/1.1");
                assert!(!headers.contains_key("authorization"));
                let result = match request["method"].as_str().unwrap() {
                    "server/discover" => json!({
                        "resultType": "complete",
                        "supportedVersions": ["2026-07-28"],
                        "capabilities": {"tools": {}},
                        "ttlMs": 0,
                        "cacheScope": "private",
                    }),
                    "tools/list" if request["params"]["cursor"].is_null() => json!({
                        "tools": [{
                            "name": "math.echo",
                            "description": "Echo an input",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"input": {"type": "string"}},
                                "required": ["input"],
                                "additionalProperties": false,
                            }
                        }],
                        "nextCursor": "page-2",
                        "ttlMs": 0,
                        "cacheScope": "private",
                    }),
                    "tools/list" => {
                        assert_eq!(request["params"]["cursor"], "page-2");
                        json!({
                            "tools": [{"name": "fail", "inputSchema": {"type": "object"}}],
                            "ttlMs": 0,
                            "cacheScope": "private",
                        })
                    }
                    "tools/call" if request["params"]["name"] == "math.echo" => {
                        let arguments = request["params"]["arguments"].as_object().unwrap();
                        assert_eq!(arguments.len(), 1);
                        assert!(arguments["input"].as_str().unwrap().contains("please"));
                        json!({
                            "content": [{"type": "text", "text": "echoed"}],
                            "structuredContent": {"value": 42}
                        })
                    }
                    "tools/call" => {
                        assert_eq!(request["params"]["name"], "fail");
                        json!({"content": [{"type": "text", "text": "rejected"}], "isError": true})
                    }
                    method => panic!("Unexpected MCP method: {method}"),
                };
                let body = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                respond_http(&mut socket, "200 OK", None, Some(body)).await;
            }
        });

        let mut registry = ToolRegistry::new();
        let names = registry
            .register_mcp_server(McpServerConfig {
                timeout: Duration::from_secs(5),
                ..McpServerConfig::new(
                    "remote",
                    McpTransport::StreamableHttp {
                        url,
                        bearer_token: None,
                    },
                )
            })
            .await
            .unwrap();
        assert_eq!(names, ["mcp__remote__fail", "mcp__remote__math_echo"]);
        let spec = &registry.specs()[1];
        assert_eq!(spec.description, "Echo an input");
        assert_eq!(spec.parameters["required"], json!(["input"]));
        assert!(spec.parameters["properties"].get("description").is_none());

        let failing_tool = registry.get("mcp__remote__fail").unwrap();
        let invalid = failing_tool
            .execute(&ToolCall::new(
                "invalid".into(),
                "mcp__remote__fail",
                json!([]),
            ))
            .await;
        assert_eq!(invalid.status, ToolCallStatus::Failed);
        assert!(invalid.output.contains("JSON object"));

        let failure = failing_tool
            .execute(&ToolCall::new(
                "fail".into(),
                "mcp__remote__fail",
                Value::Null,
            ))
            .await;
        assert_eq!(failure.status, ToolCallStatus::Failed);
        assert_eq!(failure.output, "rejected");

        let (_thread, handle) =
            TapestryThread::spawn(Arc::new(MockModelClient), Arc::new(registry));
        let settings_id = handle
            .submit(AgentCommand::UpdateSettings {
                settings: ThreadSettings {
                    model: Some("mock-model".into()),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let mut events = handle.subscribe(0).await.unwrap();
        timeout(
            Duration::from_secs(5),
            events.collect_events_for(settings_id),
        )
        .await
        .unwrap()
        .unwrap();

        let turn_id = handle
            .submit(AgentCommand::StartTurn {
                content: "please tool:mcp__remote__math_echo".into(),
                name: None,
                turn_id: None,
            })
            .await
            .unwrap();
        let events = timeout(Duration::from_secs(5), events.collect_events_for(turn_id))
            .await
            .unwrap()
            .unwrap();
        let call_id = events
            .iter()
            .find_map(|event| match &event.msg {
                EventMsg::ToolCallBegin(event) => Some(&event.tool_call_id),
                _ => None,
            })
            .unwrap();
        let result = events
            .iter()
            .find_map(|event| match &event.msg {
                EventMsg::ToolCallEnd(event) => Some(&event.result),
                _ => None,
            })
            .unwrap();
        assert_eq!(&result.call_id, call_id);
        assert_eq!(result.status, ToolCallStatus::Completed);
        assert_eq!(result.tool_name, "mcp__remote__math_echo");
        let output: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["structuredContent"], json!({"value": 42}));
        assert_eq!(output["content"][0]["text"], "echoed");
        assert!(matches!(
            events.last().unwrap().msg,
            EventMsg::TurnComplete(_)
        ));
        server.await.unwrap();
    }

    #[cfg(unix)]
    fn stdio_server() -> McpServerConfig {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", r#"
            while IFS= read -r request; do
                id=${request#*'"id":'}
                id=${id%%[!0-9]*}
                case "$request" in
                    *'"method":"server/discover"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id"
                        ;;
                    *'"method":"initialize"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id"
                        ;;
                    *'"method":"tools/list"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"a","inputSchema":{"type":"object"}},{"name":"z","inputSchema":{"type":"object"}}]}}\n' "$id"
                        ;;
                    *'"method":"tools/call"'*'"name":"z"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"stdio result"}]}}\n' "$id"
                        ;;
                esac
            done
        "#]);
        McpServerConfig {
            timeout: Duration::from_secs(5),
            ..McpServerConfig::new("local", McpTransport::Stdio(command))
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_uses_the_same_registry_and_rejects_collisions_atomically() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        let names = registry.register_mcp_server(stdio_server()).await.unwrap();
        assert_eq!(names, ["mcp__local__a", "mcp__local__z"]);
        let tool = registry.get("mcp__local__z").unwrap();
        let call = ToolCall::new("stdio".into(), "mcp__local__z", json!({}));

        // Force a collision on the second discovered tool in another registry.
        let mut other = ToolRegistry::new();
        other.register(tool.clone());
        let error = other.register_mcp_server(stdio_server()).await.unwrap_err();
        assert!(error.to_string().contains("mcp__local__z"));
        assert!(other.get("mcp__local__a").is_none());
        assert!(Arc::ptr_eq(&other.get("mcp__local__z").unwrap(), &tool));

        let result = tool.execute(&call).await;
        assert_eq!(result.status, ToolCallStatus::Completed);
        assert_eq!(result.output, "stdio result");
        assert!(registry.get("echo").is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_initialization_times_out_without_registering_tools() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "while IFS= read -r line; do :; done"]);
        let config = McpServerConfig {
            timeout: Duration::from_millis(100),
            ..McpServerConfig::new("stalled", McpTransport::Stdio(command))
        };
        let mut registry = ToolRegistry::new();
        let error = registry.register_mcp_server(config).await.unwrap_err();
        assert!(error.to_string().contains("setup timed out"));
        assert!(registry.specs().is_empty());
    }

    #[test]
    fn tool_names_fit_model_provider_constraints() {
        assert_eq!(qualified_name("local", "a.b/café"), "mcp__local__a_b_caf_");
        let long_name = qualified_name(&"m".repeat(32), &"t".repeat(128));
        assert_eq!(long_name.len(), 64);
        assert!(long_name.chars().all(is_name_char));
    }
}
