mod config;

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, ValueEnum};
use tapestry_adapter_cli::{CliEventAdapter, CliOutput};
use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, EventStore, EventSubscription, GenaiProviderConfig,
    InMemoryEventStore, MemoryCompression, MemoryCompressionMode, OpenAiChatModel, Tool,
    TraceDestination, TraceReporter, TurnRequest,
};
use tapestry_protocol::{EventAdapter, EventMsg, SessionId, SessionSettings, SubmissionId};
use tapestry_sandbox::{Sandbox, WorkspaceAccess};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Use an external read-only Codex App Server instead of ReAct (absolute executable).
    #[cfg(feature = "codex")]
    #[arg(long, requires = "codex_installation", conflicts_with_all = ["agent", "sandbox", "memory_compression", "personal_memory", "trace"])]
    codex_program: Option<PathBuf>,

    /// Trusted identity for the selected Codex installation/account.
    #[cfg(feature = "codex")]
    #[arg(long, requires = "codex_program")]
    codex_installation: Option<String>,

    /// Optional Codex model name.
    #[cfg(feature = "codex")]
    #[arg(long, requires = "codex_program")]
    codex_model: Option<String>,

    /// Agent name in the selected configuration. Omit for the built-in prompt.
    #[arg(short, long)]
    agent: Option<String>,

    /// User instruction for the first turn.
    #[arg(short, long, required_unless_present = "interactive")]
    prompt: Option<String>,

    /// Read more prompts from stdin, one per line, in the same conversation.
    #[arg(short, long)]
    interactive: bool,

    /// How to compress retained history.
    #[arg(long, value_enum, requires_all = ["memory_trigger_bytes", "memory_target_bytes"])]
    memory_compression: Option<CompressionMode>,

    /// Compress once retained history exceeds this many bytes.
    #[arg(long, requires = "memory_compression")]
    memory_trigger_bytes: Option<usize>,

    /// Keep retained history strictly below this many bytes after compression.
    #[arg(long, requires = "memory_compression")]
    memory_target_bytes: Option<usize>,

    /// Automatically extract and use personal memory in this session.
    #[arg(long)]
    personal_memory: bool,

    /// Export this turn's trace. Repeat to enable both destinations.
    #[arg(long, value_enum)]
    trace: Vec<TraceBackend>,

    /// Use the host sandbox backend for local tools, with the workspace read-only by default.
    #[arg(long, requires = "sandbox_config_dir")]
    sandbox: bool,

    /// Trusted absolute directory containing config.yaml and optional agents/.
    #[arg(long, requires = "sandbox")]
    sandbox_config_dir: Option<PathBuf>,

    /// Make the sandbox workspace writable (trusted checkouts only).
    #[arg(long, requires = "sandbox")]
    sandbox_write: bool,

    /// Optional existing, separate writable task output directory.
    #[arg(long, requires = "sandbox")]
    sandbox_output: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum CompressionMode {
    Truncate,
    Llm,
}

impl Args {
    fn compression(&self) -> Result<Option<MemoryCompression>> {
        let Some(mode) = self.memory_compression else {
            return Ok(None);
        };
        let policy = MemoryCompression {
            mode: match mode {
                CompressionMode::Truncate => MemoryCompressionMode::Truncate,
                CompressionMode::Llm => MemoryCompressionMode::Llm,
            },
            trigger_bytes: self
                .memory_trigger_bytes
                .context("missing memory trigger")?,
            target_bytes: self.memory_target_bytes.context("missing memory target")?,
        };
        ensure!(
            policy.is_valid(),
            "memory compression requires 0 < --memory-target-bytes < --memory-trigger-bytes"
        );
        Ok(Some(policy))
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum TraceBackend {
    Langfuse,
    Mlflow,
}

impl TraceBackend {
    fn destination(self) -> Result<TraceDestination> {
        fn required(name: &str) -> Result<String> {
            std::env::var(name).with_context(|| format!("set {name} to enable trace export"))
        }

        let destination = match self {
            Self::Langfuse => TraceDestination::langfuse(
                &required("LANGFUSE_HOST")?,
                &required("LANGFUSE_PUBLIC_KEY")?,
                &required("LANGFUSE_SECRET_KEY")?,
            ),
            Self::Mlflow => TraceDestination::mlflow(
                &required("MLFLOW_TRACKING_URI")?,
                &required("MLFLOW_EXPERIMENT_ID")?,
                std::env::var("MLFLOW_TRACKING_TOKEN").ok().as_deref(),
            ),
        };
        destination.context("configure trace destination")
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tapestry-cli: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    ensure!(
        args.prompt
            .as_ref()
            .is_none_or(|prompt| !prompt.trim().is_empty()),
        "prompt must not be empty"
    );
    #[cfg(feature = "codex")]
    if let Some(program) = args.codex_program.as_ref() {
        let cwd = std::env::current_dir()?.canonicalize()?;
        let mut backend = tapestry_agent_codex::CodexAgent::new(
            program,
            cwd,
            args.codex_installation
                .as_deref()
                .context("missing Codex installation ID")?,
        )?;
        if let Some(model) = args.codex_model.clone() {
            backend = backend.model(model);
        }
        let engine = AgentEngine::builder(Arc::new(tapestry_core::MockLlm))
            .external_agent_kind("codex", Arc::new(backend))
            .config(EngineConfig {
                defaults: AgentProfile {
                    kind: Some("codex".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .build()
            .await?;
        let mut diagnostics = io::stderr();
        let more_prompts = args.interactive.then(|| io::stdin().lock().lines());
        return run_engine_session(
            engine,
            None,
            args.prompt
                .into_iter()
                .map(Ok)
                .chain(more_prompts.into_iter().flatten()),
            SessionOutput {
                stdout: &mut io::stdout().lock(),
                turn_errors: args
                    .interactive
                    .then_some(&mut diagnostics as &mut dyn Write),
            },
            None,
            SessionSettings::default(),
        )
        .await;
    }
    let compression = args.compression()?;
    let more_prompts = args.interactive.then(|| io::stdin().lock().lines());
    let cwd = std::env::current_dir().context("determine current working directory")?;
    let (tools, (provider, agent_config)) = if args.sandbox {
        let config_dir = args
            .sandbox_config_dir
            .as_deref()
            .context("missing sandbox config directory")?;
        let tools = Sandbox::new(
            &cwd,
            args.sandbox_output.as_deref(),
            if args.sandbox_write {
                WorkspaceAccess::ReadWrite
            } else {
                WorkspaceAccess::ReadOnly
            },
        )
        .await
        .context("enable task sandbox")?
        .tools();
        let config = config::load_sandbox(
            config_dir,
            &cwd,
            args.sandbox_output.as_deref(),
            args.agent.as_deref(),
        )?;
        (tools, config)
    } else {
        let home = std::env::home_dir();
        (
            config::AgentConfig::builtin_tools(&cwd),
            config::load(&cwd, home.as_deref(), args.agent.as_deref())?,
        )
    };
    let reporter = if args.trace.is_empty() {
        None
    } else {
        let destinations = args
            .trace
            .into_iter()
            .map(TraceBackend::destination)
            .collect::<Result<_>>()?;
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(io::stderr)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .context("initialize trace diagnostics")?;
        Some(TraceReporter::new(destinations)?)
    };
    let mut diagnostics = io::stderr();
    run_session(
        provider,
        agent_config,
        args.agent.clone(),
        args.prompt
            .into_iter()
            .map(Ok)
            .chain(more_prompts.into_iter().flatten()),
        tools,
        SessionOutput {
            stdout: &mut io::stdout().lock(),
            turn_errors: args
                .interactive
                .then_some(&mut diagnostics as &mut dyn Write),
        },
        reporter,
        SessionSettings {
            memory_compression: compression,
            personal_memory: args.personal_memory.then_some(true),
            ..Default::default()
        },
    )
    .await
}

struct SessionOutput<'a> {
    stdout: &'a mut dyn Write,
    turn_errors: Option<&'a mut dyn Write>,
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    provider: GenaiProviderConfig,
    agent_config: config::AgentConfig,
    agent_name: Option<String>,
    prompts: impl IntoIterator<Item = io::Result<String>>,
    tools: Vec<Arc<dyn Tool>>,
    output: SessionOutput<'_>,
    reporter: Option<TraceReporter>,
    settings: SessionSettings,
) -> Result<()> {
    let client = OpenAiChatModel::from_config(&provider).context("initialize chat model")?;
    let skills = agent_config.skills().context("load agent skills")?;
    let mut engine_config = EngineConfig {
        defaults: AgentProfile {
            model: Some(provider.model),
            ..Default::default()
        },
        ..Default::default()
    };
    let profile_name = match &agent_name {
        Some(name) => {
            engine_config
                .agents
                .insert(name.clone(), agent_config.profile());
            Some(name.clone())
        }
        None => {
            engine_config.defaults.system_prompt = Some(agent_config.system_prompt.clone());
            None
        }
    };
    let mut engine_builder = AgentEngine::builder(Arc::new(client))
        .tools(tools)
        .skills(skills)
        .config(engine_config);
    if let Some(reporter) = &reporter {
        engine_builder = engine_builder.trace_reporter(reporter.clone());
    }
    let engine = engine_builder.build().await.context("build agent engine")?;
    run_engine_session(engine, profile_name, prompts, output, reporter, settings).await
}

async fn run_engine_session(
    engine: Arc<AgentEngine>,
    profile_name: Option<String>,
    prompts: impl IntoIterator<Item = io::Result<String>>,
    mut output: SessionOutput<'_>,
    reporter: Option<TraceReporter>,
    settings: SessionSettings,
) -> Result<()> {
    let store: Arc<dyn EventStore> = Arc::new(InMemoryEventStore::new());
    let mut session_id: Option<SessionId> = None;
    let result = async {
        let mut adapter = CliEventAdapter::new();

        for prompt in prompts {
            let prompt = prompt.context("read prompt")?;
            if prompt.trim().is_empty() {
                continue;
            }
            let mut request = TurnRequest::new(prompt, store.clone());
            request.session_id = session_id;
            request.profile = profile_name.clone();
            request.settings = settings.clone();
            let mut execution = engine
                .start_turn(request)
                .await
                .context("start engine turn")?;
            session_id = Some(execution.session_id);

            let configuration_submission_id = execution.configuration_submission_id;
            let submission_id = execution.submission_id;
            let configured = print_events(
                execution.events(),
                &mut adapter,
                configuration_submission_id,
                output.stdout,
            )
            .await?;
            ensure!(
                matches!(configured, EventMsg::SessionConfigured(_)),
                "agent did not acknowledge configuration"
            );

            let outcome = print_events(
                execution.events(),
                &mut adapter,
                submission_id,
                output.stdout,
            )
            .await?;
            let completion = execution.wait().await;
            if let Some(error) = submission_error(&outcome) {
                if completion.is_ok() {
                    return Err(error);
                }
                let Some(diagnostics) = output.turn_errors.as_deref_mut() else {
                    return Err(error);
                };
                writeln!(diagnostics, "tapestry-cli: {error:#}").context("write turn error")?;
                diagnostics.flush().context("flush turn error")?;
                continue;
            }
            completion.context("wait for engine turn completion")?;
            ensure!(
                matches!(outcome, EventMsg::TurnComplete(_)),
                "agent did not complete the turn"
            );
        }
        write_events(output.stdout, adapter.finish())
    }
    .await;

    if let Some(reporter) = reporter {
        reporter.flush().await;
    }
    result
}

async fn print_events(
    events: &mut EventSubscription,
    adapter: &mut CliEventAdapter,
    submission: SubmissionId,
    output: &mut dyn Write,
) -> Result<EventMsg> {
    while let Some(event) = events.next().await {
        let event = event.context("read agent event")?;
        if event.id != submission {
            continue;
        }
        write_events(output, adapter.adapt(&event))?;

        if matches!(
            event.msg,
            EventMsg::SessionConfigured(_)
                | EventMsg::TurnComplete(_)
                | EventMsg::Error(_)
                | EventMsg::TurnAborted(_)
        ) {
            return Ok(event.msg);
        }
    }
    bail!("agent event stream closed before the submission finished")
}

fn submission_error(event: &EventMsg) -> Option<anyhow::Error> {
    match event {
        EventMsg::Error(error) => Some(anyhow::anyhow!(
            "agent reported an error: {}",
            error.message
        )),
        EventMsg::TurnAborted(aborted) => Some(match &aborted.message {
            Some(message) => {
                anyhow::anyhow!("agent turn aborted ({:?}): {message}", aborted.reason)
            }
            None => anyhow::anyhow!("agent turn aborted ({:?})", aborted.reason),
        }),
        _ => None,
    }
}

fn write_events(output: &mut dyn Write, entries: Vec<CliOutput>) -> Result<()> {
    for entry in entries {
        writeln!(output, "{entry}").context("write agent output")?;
    }
    output.flush().context("flush agent output")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;

    const REVIEW_SKILL_BODY: &str = "Check the edge cases before approving.";

    #[test]
    fn sandbox_requires_an_explicit_config_directory() {
        let command = ["tapestry-cli", "-p", "review"];
        let config = ["--sandbox-config-dir", "/trusted/config"];
        assert!(Args::try_parse_from(command.into_iter().chain(["--sandbox"])).is_err());
        assert!(Args::try_parse_from(command.into_iter().chain(config)).is_err());
        let args =
            Args::try_parse_from(command.into_iter().chain(["--sandbox"]).chain(config)).unwrap();
        assert_eq!(
            args.sandbox_config_dir,
            Some(PathBuf::from("/trusted/config"))
        );
    }

    #[test]
    fn trace_destinations_are_opt_in_and_can_be_combined() {
        let default = Args::try_parse_from(["tapestry-cli", "-p", "hello"]).unwrap();
        assert!(default.trace.is_empty());

        let both = Args::try_parse_from([
            "tapestry-cli",
            "-p",
            "hello",
            "--trace",
            "langfuse",
            "--trace",
            "mlflow",
        ])
        .unwrap();
        assert!(matches!(
            both.trace.as_slice(),
            [TraceBackend::Langfuse, TraceBackend::Mlflow]
        ));
    }

    #[test]
    fn interactive_mode_accepts_stdin_and_validates_compression_thresholds() {
        assert!(Args::try_parse_from(["tapestry-cli"]).is_err());
        assert!(Args::try_parse_from(["tapestry-cli", "-i"])
            .unwrap()
            .prompt
            .is_none());
        assert!(
            Args::try_parse_from(["tapestry-cli", "-i", "--memory-compression", "llm"]).is_err()
        );

        for (trigger, target, valid) in [
            ("1000", "500", true),
            ("500", "500", false),
            ("500", "0", false),
        ] {
            let args = Args::try_parse_from([
                "tapestry-cli",
                "-i",
                "--memory-compression",
                "llm",
                "--memory-trigger-bytes",
                trigger,
                "--memory-target-bytes",
                target,
            ])
            .unwrap();
            assert_eq!(args.compression().is_ok(), valid);
        }
    }

    async fn run_against(responses: Vec<String>) -> (Result<()>, Vec<String>) {
        run_with_args(&["-a", "reviewer"], "act as a reviewer", responses).await
    }

    async fn run_with_args(
        extra_args: &[&str],
        expected_system_prompt: &'static str,
        responses: Vec<String>,
    ) -> (Result<()>, Vec<String>) {
        run_with_tool_config(
            extra_args,
            expected_system_prompt,
            responses,
            "",
            &["read_file", "shell", "write_file"],
        )
        .await
    }

    async fn run_with_tool_config(
        extra_args: &[&str],
        expected_system_prompt: &str,
        responses: Vec<String>,
        tool_config: &str,
        expected_tools: &[&str],
    ) -> (Result<()>, Vec<String>) {
        let args = Args::try_parse_from(
            ["tapestry-cli", "-p", "review this"]
                .into_iter()
                .chain(extra_args.iter().copied()),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let config_dir = cwd.path().join(".tapestry");
        std::fs::create_dir_all(config_dir.join("agents")).unwrap();
        std::fs::write(
            config_dir.join("config.yaml"),
            format!(
                "base_url: http://{}/v1\napi_key: test-key\nmodel: test-model",
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        std::fs::write(
            config_dir.join("agents/reviewer.yaml"),
            format!("system_prompt: act as a reviewer\n{tool_config}"),
        )
        .unwrap();
        if expected_tools.contains(&"load_skill") {
            for (name, description, body) in [
                (
                    "code-review",
                    "Review code changes. ".repeat(26),
                    REVIEW_SKILL_BODY,
                ),
                (
                    "summarize",
                    "Summarize documents. ".repeat(26),
                    "Write a summary.",
                ),
            ] {
                let skill_dir = config_dir.join("skills").join(name);
                std::fs::create_dir_all(&skill_dir).unwrap();
                std::fs::write(
                    skill_dir.join("SKILL.md"),
                    format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
                )
                .unwrap();
            }
        }
        let (provider, agent_config) =
            config::load(cwd.path(), None, args.agent.as_deref()).unwrap();
        let mut output = Vec::new();

        let mut diagnostics = Vec::new();
        let prompts = args
            .prompt
            .into_iter()
            .chain(args.interactive.then(|| "continue after error".to_owned()))
            .map(Ok);

        let (result, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(
                run_session(
                    provider,
                    agent_config,
                    args.agent.clone(),
                    prompts,
                    config::AgentConfig::builtin_tools(cwd.path()),
                    SessionOutput {
                        stdout: &mut output,
                        turn_errors: args
                            .interactive
                            .then_some(&mut diagnostics as &mut dyn Write),
                    },
                    None,
                    SessionSettings {
                        personal_memory: args.personal_memory.then_some(true),
                        ..Default::default()
                    },
                ),
                serve_completion(
                    listener,
                    responses,
                    expected_system_prompt,
                    expected_tools,
                    args.interactive
                )
            )
        })
        .await
        .unwrap();

        if args.interactive {
            let diagnostic = String::from_utf8(diagnostics).unwrap();
            assert!(
                diagnostic.contains("agent reported an error:"),
                "{diagnostic}"
            );
        }
        assert!(!cwd.path().join("denied-marker").exists());
        let events = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        (result, events)
    }

    fn http(status: &str, content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn tool_response(name: &str, arguments: Value) -> String {
        let chunk = serde_json::json!({"choices": [{"index": 0, "delta": {
            "tool_calls": [{"index": 0, "id": format!("call_{name}"),
                "type": "function", "function": {
                    "name": name, "arguments": arguments.to_string()
                }}]
        }, "finish_reason": null}]});
        http("200 OK", "text/event-stream", &format!(
            "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
        ))
    }

    #[tokio::test]
    async fn streams_one_prompt_and_prints_only_the_final_assistant_message() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"looks \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"approved\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, events) = run_against(vec![http("200 OK", "text/event-stream", body)]).await;
        result.unwrap();

        assert_eq!(events, ["looks approved"]);
    }

    #[tokio::test]
    async fn uses_the_default_system_prompt_without_an_agent() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, events) = run_with_args(
            &[],
            config::DEFAULT_SYSTEM_PROMPT,
            vec![http("200 OK", "text/event-stream", body)],
        )
        .await;
        result.unwrap();
        assert_eq!(events, ["hi"]);
    }

    #[tokio::test]
    async fn prints_tool_use_tool_result_and_assistant_messages() {
        let tool_call = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let answer = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, events) = run_against(vec![
            http("200 OK", "text/event-stream", tool_call),
            http("200 OK", "text/event-stream", answer),
        ])
        .await;
        result.unwrap();

        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[0], "tool call: lookup()");
        assert!(
            events[1].starts_with("tool result: lookup (not found): "),
            "{events:?}"
        );
        assert_eq!(events[2], "done");
    }

    #[tokio::test]
    async fn executes_a_builtin_shell_tool_by_default() {
        let tool_call = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"command\\\":\\\"echo builtin-ok\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let answer = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, events) = run_against(vec![
            http("200 OK", "text/event-stream", tool_call),
            http("200 OK", "text/event-stream", answer),
        ])
        .await;
        result.unwrap();
        assert_eq!(events.len(), 3, "{events:?}");
        assert!(events[0].starts_with("tool call: shell("));
        assert!(events[1].starts_with("tool result: shell: "), "{events:?}");
        assert!(events[1].contains("builtin-ok"));
        assert_eq!(events[2], "done");
    }

    #[tokio::test]
    async fn builtin_files_write_then_read_in_the_cli_working_directory() {
        let (result, events) = run_against(vec![
            tool_response("write_file", serde_json::json!({"path": "created.txt", "content": "hello files"})),
            tool_response("read_file", serde_json::json!({"path": "created.txt"})),
            http("200 OK", "text/event-stream", concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )),
        ]).await;
        result.unwrap();
        assert_eq!(events.len(), 5, "{events:?}");
        assert!(events[1].starts_with("tool result: write_file: Wrote 11 bytes"));
        assert_eq!(events[3], "tool result: read_file: hello files");
        assert_eq!(events[4], "done");
    }

    #[tokio::test]
    async fn agent_allow_tools_controls_advertisement_and_execution() {
        for (config, expected_tools, read_status) in [
            ("allow_tools: []", vec![], "not found"),
            ("allow_tools: [read_file]", vec!["read_file"], "failed"),
        ] {
            let mut responses = Vec::new();
            for (name, args) in [
                ("read_file", serde_json::json!({"path": "missing-file"})),
                (
                    "write_file",
                    serde_json::json!({"path": "denied-marker", "content": "forbidden"}),
                ),
                (
                    "shell",
                    serde_json::json!({"command": "echo forbidden > denied-marker"}),
                ),
            ] {
                let chunk = serde_json::json!({"choices": [{"index": 0, "delta": {
                    "tool_calls": [{"index": 0, "id": format!("call_{name}"), "type": "function",
                        "function": {"name": name, "arguments": args.to_string()}}]
                }, "finish_reason": null}]});
                responses.push(http("200 OK", "text/event-stream", &format!(
                    "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                )));
            }
            responses.push(http("200 OK", "text/event-stream", concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )));
            let (result, events) = run_with_tool_config(
                &["-a", "reviewer"],
                "act as a reviewer",
                responses,
                config,
                &expected_tools,
            )
            .await;
            result.unwrap();
            assert_eq!(events.len(), 7, "{events:?}");
            assert!(
                events[1].starts_with(&format!("tool result: read_file ({read_status}):")),
                "{events:?}"
            );
            assert!(
                events[3].starts_with("tool result: write_file (not found):"),
                "{events:?}"
            );
            assert!(
                events[5].starts_with("tool result: shell (not found):"),
                "{events:?}"
            );
            assert_eq!(events[6], "done");
        }
    }

    #[tokio::test]
    async fn agent_loads_configured_skill_on_demand() {
        let answer = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"reviewed\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, events) = run_with_tool_config(
            &["-a", "reviewer"],
            "act as a reviewer",
            vec![
                tool_response(
                    "load_skill",
                    serde_json::json!({"name": "code-review", "description": "Review the change"}),
                ),
                http("200 OK", "text/event-stream", answer),
            ],
            "skills: [../skills/code-review, ../skills/summarize]\nallow_tools: [load_skill]",
            &["load_skill"],
        )
        .await;
        result.unwrap();
        assert_eq!(events.last().map(String::as_str), Some("reviewed"));
    }

    #[tokio::test]
    async fn model_errors_fail_the_command_with_the_error_message() {
        let (result, events) = run_against(vec![http(
            "400 Bad Request",
            "application/json",
            "{\"error\":{\"message\":\"bad request\"}}",
        )])
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.starts_with("agent reported an error: "), "{error}");
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn interactive_session_continues_after_model_error() {
        let answer = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"continued\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, events) = run_with_args(
            &["-a", "reviewer", "--interactive"],
            "act as a reviewer",
            vec![
                http(
                    "400 Bad Request",
                    "application/json",
                    "{\"error\":{\"message\":\"bad request\"}}",
                ),
                http("200 OK", "text/event-stream", answer),
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(events, ["continued"]);
    }

    async fn serve_completion(
        listener: TcpListener,
        responses: Vec<String>,
        expected_system_prompt: &str,
        expected_tools: &[&str],
        interactive: bool,
    ) {
        for (request_index, http) in responses.into_iter().enumerate() {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
            let mut content_length = None;
            let mut authorization = None;
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => content_length = Some(value.trim().parse().unwrap()),
                    "authorization" => authorization = Some(value.trim().to_owned()),
                    _ => {}
                }
            }
            assert_eq!(authorization.as_deref(), Some("Bearer test-key"));
            let mut body = vec![0; content_length.unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            let payload: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(payload["model"], "test-model");
            assert_eq!(payload["stream"], true);
            let names: Vec<_> = payload["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, expected_tools);
            let messages = payload["messages"].as_array().unwrap();
            let system_prompt = messages
                .iter()
                .find(|message| message["role"] == "system")
                .and_then(|message| message["content"].as_str())
                .unwrap();
            if expected_tools.contains(&"load_skill") {
                let index = names.iter().position(|name| *name == "load_skill").unwrap();
                let description = payload["tools"][index]["function"]["description"]
                    .as_str()
                    .unwrap();
                assert!(description.chars().count() <= 1024);
                assert!(!description.contains("Review code changes"));
                let (base_prompt, catalog) = system_prompt.split_once("\n\n").unwrap();
                assert_eq!(base_prompt, expected_system_prompt);
                let (_, catalog) = catalog.split_once('\n').unwrap();
                let catalog: Value = serde_json::from_str(catalog).unwrap();
                assert_eq!(
                    catalog,
                    serde_json::json!([
                        {"name": "code-review", "description": "Review code changes. ".repeat(26).trim_end()},
                        {"name": "summarize", "description": "Summarize documents. ".repeat(26).trim_end()},
                    ])
                );
                if request_index == 0 {
                    assert!(!messages.iter().any(|message| {
                        message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains(REVIEW_SKILL_BODY))
                    }));
                } else {
                    assert!(messages.iter().any(|message| {
                        message["role"] == "tool"
                            && message["tool_call_id"] == "call_load_skill"
                            && message["content"]
                                .as_str()
                                .is_some_and(|text| text.contains(REVIEW_SKILL_BODY))
                    }));
                }
            } else {
                assert_eq!(system_prompt, expected_system_prompt);
            }
            assert!(messages.iter().any(|message| {
                message["role"] == "user" && message["content"] == "review this"
            }));

            if interactive && request_index > 0 {
                assert!(messages.iter().any(|message| {
                    message["role"] == "user" && message["content"] == "continue after error"
                }));
            }
            socket.get_mut().write_all(http.as_bytes()).await.unwrap();
        }
    }
}
