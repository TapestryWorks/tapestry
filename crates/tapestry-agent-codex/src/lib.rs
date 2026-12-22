//! Codex App Server stdio client. Codex retains its own reasoning/tool loop;
//! Tapestry observes outcomes and owns logical turn identities.
use async_trait::async_trait;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tapestry_core::{
    CoreError, ExternalAgentLoop, ExternalObservation, ExternalOutcome, ExternalTurnContext,
};
use tapestry_protocol::{
    MessageId, TokenUsage, ToolCallBeginEvent, ToolCallEndEvent, ToolCallId, ToolCallStatus,
    ToolResult,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{timeout, Instant},
};

const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_QUEUE: usize = 128;
fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn err(message: impl Into<String>) -> CoreError {
    CoreError::Tool(format!("Codex App Server: {}", message.into()))
}

/// Trusted local startup configuration. The initial implementation always
/// requests read-only sandbox and approvalPolicy=never; it never auto-approves.
pub struct CodexAgent {
    program: PathBuf,
    cwd: PathBuf,
    identity: String,
    model: Option<String>,
    turn_timeout: Duration,
    rpc_timeout: Duration,
}
impl CodexAgent {
    /// `installation_id` identifies the operator-selected Codex account/config.
    /// Change it when the account or Codex state directory changes.
    pub fn new(
        program: impl AsRef<Path>,
        cwd: impl AsRef<Path>,
        installation_id: &str,
    ) -> Result<Self, CoreError> {
        let program = program.as_ref();
        let cwd = cwd.as_ref();
        if !program.is_absolute() || !cwd.is_absolute() || installation_id.trim().is_empty() {
            return Err(err(
                "absolute executable and cwd and nonempty installation ID required",
            ));
        }
        let program = program
            .canonicalize()
            .map_err(|_| err("executable path unavailable"))?;
        let cwd = cwd
            .canonicalize()
            .map_err(|_| err("workspace path unavailable"))?;
        if !program.is_file() || !cwd.is_dir() {
            return Err(err("invalid executable or workspace"));
        }
        let identity = hex_digest(
            format!(
                "codex\0{}\0{}\0{installation_id}\0read-only\0never",
                program.display(),
                cwd.display()
            )
            .as_bytes(),
        );
        Ok(Self {
            program,
            cwd,
            identity,
            model: None,
            turn_timeout: Duration::from_secs(300),
            rpc_timeout: Duration::from_secs(30),
        })
    }
    pub fn model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        self.identity = hex_digest(format!("{}\0{model}", self.identity).as_bytes());
        self.model = Some(model);
        self
    }
    pub fn timeouts(mut self, rpc: Duration, turn: Duration) -> Result<Self, CoreError> {
        if rpc.is_zero() || turn.is_zero() {
            return Err(err("nonzero timeouts required"));
        }
        self.rpc_timeout = rpc;
        self.turn_timeout = turn;
        Ok(self)
    }
    fn verify_policy(&self, response: &Value) -> Result<(), CoreError> {
        let cwd = response["cwd"]
            .as_str()
            .ok_or_else(|| err("missing effective cwd"))?;
        if Path::new(cwd) != self.cwd
            || response["approvalPolicy"] != "never"
            || response["sandbox"]["type"] != "readOnly"
            || response["sandbox"]["networkAccess"]
                .as_bool()
                .unwrap_or(false)
            || self
                .model
                .as_ref()
                .is_some_and(|m| response["model"].as_str() != Some(m))
        {
            return Err(err(
                "server returned a different or more permissive effective policy",
            ));
        }
        Ok(())
    }
    fn policy(&self) -> Value {
        let mut p = json!({"cwd":self.cwd,"sandbox":"read-only","approvalPolicy":"never"});
        if let Some(model) = &self.model {
            p["model"] = json!(model);
        }
        p
    }
}

enum RpcReply {
    Result(Value),
    Rejected,
}

struct Rpc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    frame: Vec<u8>,
    next_id: u64,
    pending: VecDeque<Value>,
    rpc_timeout: Duration,
}
impl Rpc {
    fn spawn(cfg: &CodexAgent) -> Result<Self, CoreError> {
        let env = [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "TMPDIR",
            "LANG",
            "LC_ALL",
            "CODEX_HOME",
            "OPENAI_API_KEY",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ];
        let mut command = Command::new(&cfg.program);
        command.env_clear().envs(
            env.into_iter()
                .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        );
        let mut child = command
            .args(["app-server", "--listen", "stdio://"])
            .current_dir(&cfg.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| err("could not launch child"))?;
        let stdin = child.stdin.take().ok_or_else(|| err("missing stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| err("missing stdout"))?;
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            frame: Vec::new(),
            next_id: 0,
            pending: VecDeque::new(),
            rpc_timeout: cfg.rpc_timeout,
        })
    }
    async fn send(&mut self, value: Value) -> Result<(), CoreError> {
        let mut bytes = serde_json::to_vec(&value).map_err(|_| err("cannot encode request"))?;
        if bytes.len() > MAX_FRAME {
            return Err(err("request too large"));
        }
        bytes.push(b'\n');
        let stdin = self.stdin.as_mut().ok_or_else(|| err("stdin closed"))?;
        timeout(self.rpc_timeout, stdin.write_all(&bytes))
            .await
            .map_err(|_| err("write timeout"))?
            .map_err(|_| err("write failed"))?;
        Ok(())
    }
    // Persistent frame buffer ensures interruption of this future does not
    // lose bytes already read. Bounded before allocation/append.
    async fn receive(&mut self) -> Result<Value, CoreError> {
        loop {
            let buf = self
                .stdout
                .fill_buf()
                .await
                .map_err(|_| err("read failed"))?;
            if buf.is_empty() {
                return Err(err("child closed stdout"));
            }
            let n = buf
                .iter()
                .position(|b| *b == b'\n')
                .map_or(buf.len(), |i| i + 1);
            let complete = buf[n - 1] == b'\n';
            if self.frame.len() + n > MAX_FRAME {
                return Err(err("oversized response"));
            }
            self.frame.extend_from_slice(&buf[..n]);
            self.stdout.consume(n);
            if complete {
                let value =
                    serde_json::from_slice(&self.frame).map_err(|_| err("malformed NDJSON"));
                self.frame.clear();
                return value;
            }
        }
    }
    async fn read_non_request(&mut self) -> Result<Value, CoreError> {
        let v = self.receive().await?;
        if v.get("method").is_some() && v.get("id").is_some() {
            // No server-initiated requests are supported. Fail closed and
            // decline by RPC error instead of approving unknown actions.
            self.send(json!({"id":v["id"],"error":{"code":-32601,"message":"client request not supported"}})).await?;
            return Err(err("unexpected server request; no approval granted"));
        }
        Ok(v)
    }
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, CoreError> {
        match self.request_reply(method, params).await? {
            RpcReply::Result(value) => Ok(value),
            RpcReply::Rejected => Err(err(format!("{method} rejected"))),
        }
    }
    // A well-formed rejection is distinct from a broken transport/protocol.
    async fn request_reply(&mut self, method: &str, params: Value) -> Result<RpcReply, CoreError> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        let limit = Instant::now() + self.rpc_timeout;
        loop {
            let v = tokio::time::timeout_at(limit, self.read_non_request())
                .await
                .map_err(|_| err(format!("{method} timed out")))??;
            if v.get("id") == Some(&json!(id)) {
                if let Some(error) = v.get("error") {
                    if v.get("result").is_some()
                        || error["code"].as_i64().is_none()
                        || error["message"].as_str().is_none()
                    {
                        return Err(err("malformed RPC error response"));
                    }
                    return Ok(RpcReply::Rejected);
                }
                return v
                    .get("result")
                    .cloned()
                    .map(RpcReply::Result)
                    .ok_or_else(|| err("missing result"));
            }
            if v.get("id").is_some() {
                return Err(err("uncorrelated RPC response"));
            }
            if self.pending.len() >= MAX_QUEUE {
                return Err(err("notification queue overflow"));
            }
            self.pending.push_back(v);
        }
    }
    async fn next(&mut self) -> Result<Value, CoreError> {
        if let Some(v) = self.pending.pop_front() {
            Ok(v)
        } else {
            self.read_non_request().await
        }
    }
    async fn close(&mut self) {
        self.stdin.take();
        if timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}
fn s<'a>(v: &'a Value, key: &str) -> Result<&'a str, CoreError> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err(format!("missing {key}")))
}
fn usage(v: &Value) -> Option<TokenUsage> {
    let input = v["inputTokens"].as_u64()?;
    let read = v["cachedInputTokens"].as_u64()?;
    let write = v["cacheWriteInputTokens"].as_u64().unwrap_or(0);
    Some(TokenUsage {
        input_tokens: input.checked_sub(read)?.checked_sub(write)?,
        output_tokens: v["outputTokens"].as_u64()?,
        cache_read_tokens: read,
        cache_write_tokens: write,
    })
}
fn subtract(a: TokenUsage, b: TokenUsage) -> Option<TokenUsage> {
    Some(TokenUsage {
        input_tokens: a.input_tokens.checked_sub(b.input_tokens)?,
        output_tokens: a.output_tokens.checked_sub(b.output_tokens)?,
        cache_read_tokens: a.cache_read_tokens.checked_sub(b.cache_read_tokens)?,
        cache_write_tokens: a.cache_write_tokens.checked_sub(b.cache_write_tokens)?,
    })
}

#[derive(Default)]
struct Items {
    text_ids: HashMap<String, MessageId>,
    finished_text: HashSet<String>,
    tools: HashMap<String, (ToolCallId, String)>,
    finished_tools: HashSet<String>,
    last: Option<String>,
    usage: Option<TokenUsage>,
}
impl Items {
    async fn message(
        &mut self,
        ctx: &mut ExternalTurnContext<'_>,
        id: &str,
    ) -> Result<MessageId, CoreError> {
        if let Some(id) = self.text_ids.get(id) {
            return Ok(*id);
        }
        let mid = MessageId::new();
        ctx.observe(ExternalObservation::MessageStart(mid)).await?;
        self.text_ids.insert(id.into(), mid);
        Ok(mid)
    }
    async fn item(
        &mut self,
        ctx: &mut ExternalTurnContext<'_>,
        item: &Value,
        done: bool,
        turn: &str,
    ) -> Result<(), CoreError> {
        let kind = s(item, "type")?;
        let id = s(item, "id")?;
        if kind == "agentMessage" {
            if self.finished_text.contains(id) {
                return Ok(());
            }
            let mid = self.message(ctx, id).await?;
            if done {
                let text = item["text"]
                    .as_str()
                    .ok_or_else(|| err("missing final message text"))?
                    .to_owned();
                ctx.observe(ExternalObservation::MessageComplete {
                    id: mid,
                    text: text.clone(),
                })
                .await?;
                self.finished_text.insert(id.into());
                self.last = Some(text);
            }
        } else if matches!(
            kind,
            "commandExecution"
                | "fileChange"
                | "mcpToolCall"
                | "dynamicToolCall"
                | "webSearch"
                | "collabAgentToolCall"
        ) {
            if self.finished_tools.contains(id) {
                return Ok(());
            }
            let (cid, name) = if let Some(pair) = self.tools.get(id) {
                pair.clone()
            } else {
                let name = format!("codex.{kind}");
                let cid = ToolCallId::from(format!("codex:{turn}:{id}"));
                let args = match kind {
                    "commandExecution" => json!({"command":item["command"],"cwd":item["cwd"]}),
                    "mcpToolCall" => {
                        json!({"server":item["server"],"tool":item["tool"],"arguments":item["arguments"]})
                    }
                    "dynamicToolCall" => {
                        json!({"tool":item["tool"],"arguments":item["arguments"]})
                    }
                    "webSearch" => json!({"query":item["query"],"action":item["action"]}),
                    "fileChange" => json!({"changes":item["changes"]}),
                    // Preserve provider-specific fields without re-executing the action.
                    _ => item.clone(),
                };
                ctx.observe(ExternalObservation::ToolStart(ToolCallBeginEvent {
                    tool_call_id: cid.clone(),
                    tool_name: name.clone(),
                    arguments: args,
                }))
                .await?;
                self.tools
                    .insert(id.to_owned(), (cid.clone(), name.clone()));
                (cid, name)
            };
            if done {
                let status = item["status"].as_str();
                let success = match kind {
                    // Web search has no common status field; item/completed
                    // (or the completed turn snapshot) is its terminal evidence.
                    "webSearch" if status.is_none() => true,
                    "commandExecution" => {
                        status == Some("completed") && item["exitCode"].as_i64() == Some(0)
                    }
                    "dynamicToolCall" => {
                        status == Some("completed") && item["success"].as_bool() == Some(true)
                    }
                    "mcpToolCall" => status == Some("completed") && item["error"].is_null(),
                    _ => status == Some("completed"),
                };
                // Keep shell text compatible with existing consumers. Other
                // item types carry structured data, not aggregatedOutput.
                let output = if kind == "commandExecution" {
                    item["aggregatedOutput"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| item.to_string())
                } else {
                    item.to_string()
                };
                ctx.observe(ExternalObservation::ToolComplete(ToolCallEndEvent {
                    result: ToolResult {
                        call_id: cid,
                        tool_name: name,
                        output,
                        status: if success {
                            ToolCallStatus::Completed
                        } else {
                            ToolCallStatus::Failed
                        },
                    },
                    duration_ms: item["durationMs"].as_u64(),
                }))
                .await?;
                self.finished_tools.insert(id.into());
            }
        }
        Ok(())
    }
}
#[async_trait]
impl ExternalAgentLoop for CodexAgent {
    fn identity(&self) -> &str {
        &self.identity
    }
    fn model_label(&self) -> &str {
        self.model.as_deref().unwrap_or("codex")
    }
    async fn run(
        &self,
        ctx: &mut ExternalTurnContext<'_>,
        input: &str,
    ) -> Result<ExternalOutcome, CoreError> {
        let mut rpc = Rpc::spawn(self)?;
        let outcome = timeout(self.turn_timeout, self.run_rpc(&mut rpc, ctx, input))
            .await
            .map_err(|_| err("turn deadline exceeded; remote outcome uncertain"));
        rpc.close().await;
        outcome?
    }
}
impl CodexAgent {
    async fn run_rpc(
        &self,
        rpc: &mut Rpc,
        ctx: &mut ExternalTurnContext<'_>,
        input: &str,
    ) -> Result<ExternalOutcome, CoreError> {
        rpc.request("initialize",json!({"clientInfo":{"name":"tapestry","title":"Tapestry","version":env!("CARGO_PKG_VERSION")}})).await?;
        rpc.send(json!({"method":"initialized"})).await?;
        if ctx.is_cancelled() {
            return Ok(ExternalOutcome::Interrupted);
        }
        let mut params = self.policy();
        let thread = if let Some(thread) = ctx.thread_id() {
            let thread = thread.to_owned();
            params["threadId"] = json!(thread);
            let r = rpc.request("thread/resume", params).await?;
            self.verify_policy(&r)?;
            if s(&r["thread"], "id")? != thread {
                return Err(err("resume returned another thread"));
            }
            // Validate that the server thread was not advanced outside the journal.
            let state = rpc
                .request(
                    "thread/read",
                    json!({"threadId":thread,"includeTurns":true}),
                )
                .await?;
            if s(&state["thread"], "id")? != thread {
                return Err(err("read returned another thread"));
            }
            let turns = state["thread"]["turns"]
                .as_array()
                .ok_or_else(|| err("remote turn history missing"))?;
            match (ctx.previous_turn_id(),turns.last()) {
                (None,None)=>{},
                (Some(expected),Some(last)) if last["id"].as_str()==Some(expected) && matches!(last["status"].as_str(),Some("completed"|"interrupted"))=>{},
                _=>return Err(err("remote thread advanced or prior outcome uncertain; explicit reconciliation required")),
            }
            thread
        } else {
            params["ephemeral"] = json!(false);
            let r = rpc.request("thread/start", params).await?;
            self.verify_policy(&r)?;
            s(&r["thread"], "id")?.to_owned()
        };
        ctx.bind_thread(thread.clone()).await?;
        if ctx.is_cancelled() {
            return Ok(ExternalOutcome::Interrupted);
        }
        let before = ctx.cumulative_usage();
        let r=rpc.request("turn/start",json!({"threadId":thread,"input":[{"type":"text","text":input}],"approvalPolicy":"never","sandboxPolicy":{"type":"readOnly","networkAccess":false}})).await?;
        let turn = s(&r["turn"], "id")?.to_owned();
        ctx.bind_turn(turn.clone()).await?;
        let mut items = Items::default();
        let mut cancel = ctx.cancellation();
        let mut started = false;
        let mut interrupted = false;
        loop {
            // A start response is not sufficient proof the turn is active.
            // Wait for turn/started or a matching execution item, then interrupt.
            if started && !interrupted && *cancel.borrow() {
                interrupted = true;
                // An explicit rejection can race a terminal event. Transport,
                // protocol and unsolicited-request errors must fail closed.
                let _reply = rpc
                    .request_reply("turn/interrupt", json!({"threadId":thread,"turnId":turn}))
                    .await?;
            }
            let v = if started && !interrupted {
                tokio::select! {r=rpc.next()=>r?, r=cancel.changed()=>{ if r.is_err(){return Err(err("cancel channel closed"));} continue; }}
            } else {
                rpc.next().await?
            };
            let p = &v["params"];
            if p["threadId"].as_str() != Some(&thread) {
                continue;
            }
            let method = v["method"].as_str().unwrap_or("");
            let event_turn = p["turnId"].as_str().or_else(|| p["turn"]["id"].as_str());
            if event_turn != Some(&turn) {
                continue;
            }
            match method {
                "turn/started" => started = true,
                "item/started" => {
                    started = true;
                    items.item(ctx, &p["item"], false, &turn).await?;
                }
                "item/completed" => {
                    started = true;
                    items.item(ctx, &p["item"], true, &turn).await?;
                }
                "item/agentMessage/delta" => {
                    started = true;
                    let id = s(p, "itemId")?;
                    if !items.finished_text.contains(id) {
                        let mid = items.message(ctx, id).await?;
                        ctx.observe(ExternalObservation::MessageDelta {
                            id: mid,
                            delta: p["delta"]
                                .as_str()
                                .ok_or_else(|| err("missing delta"))?
                                .to_owned(),
                        })
                        .await?;
                    }
                }
                "thread/tokenUsage/updated" => items.usage = usage(&p["tokenUsage"]["total"]),
                "turn/completed" => {
                    let status = s(&p["turn"], "status")?;
                    if let Some(final_items) = p["turn"]["items"].as_array() {
                        for item in final_items {
                            // Interrupted commands may still be listed as running;
                            // don't invent completion for them.
                            if item["type"] == "agentMessage"
                                || (status == "completed"
                                    && item["type"] == "webSearch"
                                    && item["status"].is_null())
                                || item["status"].as_str().is_some_and(|s| {
                                    matches!(s, "completed" | "failed" | "declined" | "interrupted")
                                })
                            {
                                items.item(ctx, item, true, &turn).await?;
                            }
                        }
                    }
                    if let Some(text) = p["turn"]["items"]
                        .as_array()
                        .and_then(|items| {
                            items
                                .iter()
                                .rev()
                                .find(|item| item["type"] == "agentMessage")
                        })
                        .and_then(|item| item["text"].as_str())
                    {
                        items.last = Some(text.to_owned());
                    }
                    ctx.report_usage(
                        items.usage,
                        items
                            .usage
                            .and_then(|total| before.and_then(|b| subtract(total, b))),
                    )
                    .await?;
                    return match status {
                        "completed" => Ok(ExternalOutcome::Completed {
                            last_message: items.last,
                        }),
                        "interrupted" => Ok(ExternalOutcome::Interrupted),
                        _ => Err(err("remote turn failed or unknown terminal status")),
                    };
                }
                _ => {}
            }
        }
    }
}
