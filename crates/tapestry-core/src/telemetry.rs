//! Opt-in export of completed agent turn traces via OTLP/HTTP.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use opentelemetry_proto::tonic::{
    collector::trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse},
    common::v1::{any_value::Value, AnyValue, InstrumentationScope, KeyValue},
    resource::v1::Resource,
    trace::v1::{span, status::StatusCode, ResourceSpans, ScopeSpans, Span, Status},
};
use prost::Message;
use reqwest::header::{HeaderValue, CONTENT_TYPE};
use tapestry_protocol::{EventMsg, FinishReason, SessionId, SubmissionId, TokenUsage, TurnId};
use tokio::sync::Semaphore;
use tracing::warn;
use url::{Host, Url};
use uuid::Uuid;

use crate::error::CoreError;

const MAX_PENDING_TRACES: u32 = 16;
const EXPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// One OTLP/HTTP trace destination. Hosts may include a reverse proxy path prefix.
pub struct TraceDestination {
    endpoint: Url,
    auth: Auth,
}

enum Auth {
    Langfuse {
        public_key: String,
        secret_key: String,
    },
    Mlflow {
        experiment_id: HeaderValue,
        bearer_token: Option<HeaderValue>,
    },
}

impl TraceDestination {
    pub fn langfuse(host: &str, public_key: &str, secret_key: &str) -> Result<Self, CoreError> {
        if public_key.trim().is_empty() || secret_key.trim().is_empty() || public_key.contains(':')
        {
            return Err(CoreError::InvalidInput("invalid Langfuse API keys".into()));
        }
        Ok(Self {
            endpoint: endpoint(host, "api/public/otel/v1/traces", true)?,
            auth: Auth::Langfuse {
                public_key: public_key.into(),
                secret_key: secret_key.into(),
            },
        })
    }

    pub fn mlflow(
        tracking_uri: &str,
        experiment_id: &str,
        bearer_token: Option<&str>,
    ) -> Result<Self, CoreError> {
        if experiment_id.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "MLflow experiment ID is required".into(),
            ));
        }
        let experiment_id = HeaderValue::from_str(experiment_id)
            .map_err(|_| CoreError::InvalidInput("invalid MLflow experiment ID".into()))?;
        let bearer_token = bearer_token
            .map(|token| {
                if token.trim().is_empty() {
                    return Err(CoreError::InvalidInput(
                        "invalid MLflow bearer token".into(),
                    ));
                }
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| CoreError::InvalidInput("invalid MLflow bearer token".into()))?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        Ok(Self {
            endpoint: endpoint(tracking_uri, "v1/traces", bearer_token.is_some())?,
            auth: Auth::Mlflow {
                experiment_id,
                bearer_token,
            },
        })
    }

    fn name(&self) -> &'static str {
        match self.auth {
            Auth::Langfuse { .. } => "langfuse",
            Auth::Mlflow { .. } => "mlflow",
        }
    }

    async fn export(&self, client: &reqwest::Client, body: Vec<u8>) {
        let request = client
            .post(self.endpoint.clone())
            .header(CONTENT_TYPE, "application/x-protobuf")
            .body(body);
        let destination = self.name();
        let request = match &self.auth {
            Auth::Langfuse {
                public_key,
                secret_key,
            } => request
                .basic_auth(public_key, Some(secret_key))
                .header("x-langfuse-ingestion-version", "4"),
            Auth::Mlflow {
                experiment_id,
                bearer_token,
            } => {
                let request = request.header("x-mlflow-experiment-id", experiment_id);
                match bearer_token {
                    Some(token) => request.header(reqwest::header::AUTHORIZATION, token),
                    None => request,
                }
            }
        };
        match request.send().await {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(bytes) => match ExportTraceServiceResponse::decode(bytes) {
                    Ok(decoded) => {
                        if let Some(partial) = decoded.partial_success {
                            if partial.rejected_spans > 0 || !partial.error_message.is_empty() {
                                warn!(
                                    destination,
                                    rejected_spans = partial.rejected_spans,
                                    "trace export received an OTLP partial success response"
                                );
                            }
                        }
                    }
                    Err(_) => warn!(destination, "invalid OTLP trace response"),
                },
                Err(_) => warn!(destination, "could not read OTLP trace response"),
            },
            Ok(response) => {
                warn!(destination, status = %response.status(), "trace export rejected")
            }
            Err(error) => warn!(
                destination,
                timeout = error.is_timeout(),
                "trace export request failed"
            ),
        }
    }
}

fn endpoint(host: &str, suffix: &str, authenticated: bool) -> Result<Url, CoreError> {
    let invalid = || {
        CoreError::InvalidInput(
            "trace destination must be an HTTP(S) base URL without credentials, query or fragment"
                .into(),
        )
    };
    let mut url = Url::parse(host).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    if authenticated && url.scheme() == "http" && !is_loopback(&url) {
        return Err(CoreError::InvalidInput(
            "trace destination credentials require HTTPS outside loopback".into(),
        ));
    }
    url.path_segments_mut()
        .map_err(|_| invalid())?
        .pop_if_empty()
        .extend(suffix.split('/'));
    Ok(url)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain == "localhost",
        Some(Host::Ipv4(addr)) => addr.is_loopback(),
        Some(Host::Ipv6(addr)) => addr.is_loopback(),
        None => false,
    }
}

struct TraceExporter {
    destination: TraceDestination,
    client: reqwest::Client,
    slots: Arc<Semaphore>,
}

impl TraceExporter {
    fn new(destination: TraceDestination) -> Result<Self, CoreError> {
        let mut client = reqwest::Client::builder()
            .timeout(EXPORT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        if destination.endpoint.scheme() == "http" && is_loopback(&destination.endpoint) {
            // Keep loopback traffic local even when the environment configures an HTTP proxy.
            client = client.no_proxy();
        }
        let client = client
            .build()
            .map_err(|_| CoreError::Internal("could not initialize trace HTTP client".into()))?;
        Ok(Self {
            destination,
            client,
            slots: Arc::new(Semaphore::new(MAX_PENDING_TRACES as usize)),
        })
    }
}

/// Asynchronously exports each completed turn to all configured destinations.
/// Clones share a client and a separate in-flight limit for each destination.
#[derive(Clone)]
pub struct TraceReporter {
    exporters: Arc<[TraceExporter]>,
}

impl TraceReporter {
    pub fn new(destinations: Vec<TraceDestination>) -> Result<Self, CoreError> {
        if destinations.is_empty() {
            return Err(CoreError::InvalidInput(
                "at least one trace destination is required".into(),
            ));
        }
        let exporters = destinations
            .into_iter()
            .map(TraceExporter::new)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            exporters: exporters.into(),
        })
    }

    /// Wait for outstanding exports. Call after the producers have finished
    /// submitting turns when shutting down the runtime.
    pub async fn flush(&self) {
        join_all(
            self.exporters
                .iter()
                .map(|exporter| exporter.slots.acquire_many(MAX_PENDING_TRACES)),
        )
        .await;
    }

    pub(crate) fn submit(&self, trace: TurnTrace, failed: bool) {
        let mut pending = Vec::new();
        for (index, exporter) in self.exporters.iter().enumerate() {
            match Arc::clone(&exporter.slots).try_acquire_owned() {
                Ok(permit) => pending.push((index, permit)),
                Err(_) => warn!(
                    destination = exporter.destination.name(),
                    "trace export is at capacity; dropping turn trace"
                ),
            }
        }
        if pending.is_empty() {
            return;
        }
        let exporters = Arc::clone(&self.exporters);
        let payload = trace.finish(failed);
        tokio::spawn(async move {
            let body = payload.encode_to_vec();
            join_all(pending.into_iter().map(|(index, permit)| {
                let exporter = &exporters[index];
                let body = body.clone();
                async move {
                    let _permit = permit;
                    exporter.destination.export(&exporter.client, body).await;
                }
            }))
            .await;
        });
    }
}

pub(crate) struct TurnTrace {
    root: Span,
    steps: Vec<Span>,
    conversation: KeyValue,
    finish_reason: Option<FinishReason>,
}

impl TurnTrace {
    pub(crate) fn new(session: SessionId, turn: TurnId, submission: SubmissionId) -> Self {
        let conversation = attribute("gen_ai.conversation.id", session.to_string());
        let root = Span {
            trace_id: Uuid::new_v4().as_bytes().to_vec(),
            span_id: span_id(),
            name: "agent.turn".into(),
            kind: span::SpanKind::Internal as i32,
            start_time_unix_nano: now_nanos(),
            attributes: vec![
                attribute("langfuse.observation.type", "agent"),
                conversation.clone(),
                attribute("gen_ai.operation.name", "invoke_agent"),
                attribute("tapestry.session_id", session.to_string()),
                attribute("tapestry.turn_id", turn.to_string()),
                attribute("tapestry.submission_id", submission.to_string()),
            ],
            ..Default::default()
        };
        Self {
            root,
            steps: Vec::new(),
            conversation,
            finish_reason: None,
        }
    }

    pub(crate) fn model(&self, model: &str, iteration: u32) -> Span {
        self.model_step("agent.model", model, iteration)
    }

    pub(crate) fn memory_summary(&self, model: &str, iteration: u32) -> Span {
        self.model_step("agent.memory.summarize", model, iteration)
    }

    pub(crate) fn personal_memory(&self, model: &str, iteration: u32) -> Span {
        self.model_step("agent.memory.extract", model, iteration)
    }

    fn model_step(&self, name: &str, model: &str, iteration: u32) -> Span {
        self.step(
            name,
            span::SpanKind::Client,
            vec![
                attribute("langfuse.observation.type", "generation"),
                attribute("gen_ai.operation.name", "chat"),
                attribute("gen_ai.request.model", model),
                integer_attribute("tapestry.iteration", i64::from(iteration)),
            ],
        )
    }

    pub(crate) fn tool(&self, name: &str, call_id: &str, iteration: u32) -> Span {
        self.step(
            "agent.tool",
            span::SpanKind::Internal,
            vec![
                attribute("langfuse.observation.type", "tool"),
                attribute("gen_ai.operation.name", "execute_tool"),
                attribute("gen_ai.tool.name", name),
                attribute("gen_ai.tool.call.id", call_id),
                integer_attribute("tapestry.iteration", i64::from(iteration)),
            ],
        )
    }

    fn step(&self, name: &str, kind: span::SpanKind, mut attributes: Vec<KeyValue>) -> Span {
        attributes.push(self.conversation.clone());
        Span {
            trace_id: self.root.trace_id.clone(),
            span_id: span_id(),
            parent_span_id: self.root.span_id.clone(),
            name: name.into(),
            kind: kind as i32,
            start_time_unix_nano: now_nanos(),
            attributes,
            ..Default::default()
        }
    }

    pub(crate) fn finish_model(&mut self, mut span: Span, usage: Option<TokenUsage>) {
        if let Some(usage) = usage {
            record_usage(&mut span, usage);
        }
        self.finish_step(
            span,
            if usage.is_none() {
                "model_error"
            } else {
                "completed"
            },
        );
    }

    pub(crate) fn finish_step(&mut self, mut span: Span, outcome: &'static str) {
        span.attributes.push(attribute("tapestry.outcome", outcome));
        finish_span(&mut span, !matches!(outcome, "completed" | "skipped"));
        self.steps.push(span);
    }

    pub(crate) fn observe(&mut self, msg: &EventMsg) {
        match msg {
            EventMsg::TokenCount(count) => self.root.attributes.push(integer_attribute(
                "tapestry.total_tokens",
                i64::try_from(count.usage.total_tokens()).unwrap_or(i64::MAX),
            )),
            EventMsg::TurnComplete(complete) => self.finish_reason = Some(complete.finish_reason),
            EventMsg::Warning(_) => self.root.events.push(span::Event {
                name: "agent.warning".into(),
                time_unix_nano: now_nanos(),
                ..Default::default()
            }),
            _ => {}
        }
    }

    fn finish(mut self, failed: bool) -> ExportTraceServiceRequest {
        let reason = self.finish_reason.map(|reason| match reason {
            FinishReason::Completed => "completed",
            FinishReason::ExceedMaxIters => "exceed_max_iters",
        });
        if let Some(reason) = reason {
            self.root
                .attributes
                .push(attribute("tapestry.finish_reason", reason));
        }
        let outcome = if failed {
            "error"
        } else {
            reason.unwrap_or("completed")
        };
        self.root
            .attributes
            .push(attribute("tapestry.outcome", outcome));
        finish_span(&mut self.root, outcome != "completed");
        let mut spans = vec![self.root];
        spans.append(&mut self.steps);
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![attribute("service.name", "tapestry")],
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "tapestry-core".into(),
                        ..Default::default()
                    }),
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }
}

fn finish_span(span: &mut Span, failed: bool) {
    span.end_time_unix_nano = now_nanos().max(span.start_time_unix_nano);
    span.status = Some(Status {
        code: if failed {
            StatusCode::Error
        } else {
            StatusCode::Ok
        } as i32,
        ..Default::default()
    });
}

fn now_nanos() -> u64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX)
}

fn span_id() -> Vec<u8> {
    Uuid::new_v4().as_bytes()[8..].to_vec()
}

fn record_usage(span: &mut Span, usage: TokenUsage) {
    let input = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    for (key, tokens) in [
        ("gen_ai.usage.input_tokens", input),
        ("gen_ai.usage.output_tokens", usage.output_tokens),
        (
            "gen_ai.usage.cache_read.input_tokens",
            usage.cache_read_tokens,
        ),
        (
            "gen_ai.usage.cache_creation.input_tokens",
            usage.cache_write_tokens,
        ),
    ] {
        span.attributes.push(integer_attribute(
            key,
            i64::try_from(tokens).unwrap_or(i64::MAX),
        ));
    }
}

fn attribute(key: &str, value: impl Into<String>) -> KeyValue {
    key_value(key, Value::StringValue(value.into()))
}

fn integer_attribute(key: &str, value: i64) -> KeyValue {
    key_value(key, Value::IntValue(value))
}

fn key_value(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use tapestry_protocol::{Command, ModelRequest, ModelResponse, SessionSettings};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{EchoTool, Llm, MockLlm, Tools};

    async fn receive(
        listener: &TcpListener,
        response_status: &str,
    ) -> (String, ExportTraceServiceRequest) {
        let (stream, _) = tokio::time::timeout(EXPORT_TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        loop {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            if headers.ends_with("\r\n\r\n") {
                break;
            }
        }
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
            .unwrap()
            .1
            .trim()
            .parse()
            .unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let response = format!(
            "HTTP/1.1 {response_status}\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        (
            headers,
            ExportTraceServiceRequest::decode(body.as_slice()).unwrap(),
        )
    }

    async fn run_turn(
        reporter: TraceReporter,
        model: Arc<dyn Llm>,
        prompt: &str,
        max_tool_iterations: Option<u32>,
    ) -> Vec<tapestry_protocol::Event> {
        let mut tools = Tools::new();
        tools.register(Arc::new(EchoTool));
        let engine = crate::AgentEngine::builder(model)
            .tool_registry(&tools)
            .trace_reporter(reporter.clone())
            .build()
            .await
            .unwrap();
        let (session, handle) = engine.session_builder(None).unwrap().spawn();
        let mut events = handle.subscribe(0).await.unwrap();
        handle
            .submit(Command::UpdateSettings {
                settings: SessionSettings {
                    model: Some("test-model".into()),
                    max_tool_iterations,
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let submission = handle
            .submit(Command::StartTurn {
                content: prompt.into(),
                name: None,
                turn_id: None,
            })
            .await
            .unwrap();
        let result = events.collect_events_for(submission).await.unwrap();
        drop(handle);
        session.join().await.unwrap();
        reporter.flush().await;
        result
    }

    fn spans(request: &ExportTraceServiceRequest) -> &[Span] {
        &request.resource_spans[0].scope_spans[0].spans
    }

    fn value<'a>(span: &'a Span, key: &str) -> &'a Value {
        span.attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .unwrap()
            .value
            .as_ref()
            .unwrap()
            .value
            .as_ref()
            .unwrap()
    }

    #[test]
    fn summary_spans_export_usage_and_timeout_as_separate_steps() {
        let mut trace = TurnTrace::new(SessionId::new(), TurnId::new(), SubmissionId::new());
        let summary = trace.memory_summary("test-model", 0);
        trace.finish_model(
            summary,
            Some(TokenUsage {
                input_tokens: 3,
                output_tokens: 5,
                ..Default::default()
            }),
        );
        let timed_out = trace.memory_summary("test-model", 0);
        trace.finish_step(timed_out, "timeout");
        let request = trace.finish(false);
        let [root, summary, timed_out] = spans(&request) else {
            panic!("expected a root span and two summary spans");
        };
        for span in [summary, timed_out] {
            assert_eq!(span.name, "agent.memory.summarize");
            assert_eq!(span.parent_span_id, root.span_id);
        }
        assert_eq!(
            value(summary, "gen_ai.usage.input_tokens"),
            &Value::IntValue(3)
        );
        assert_eq!(
            value(summary, "gen_ai.usage.output_tokens"),
            &Value::IntValue(5)
        );
        assert_eq!(
            value(timed_out, "tapestry.outcome"),
            &Value::StringValue("timeout".into())
        );
        assert_eq!(
            timed_out.status.as_ref().unwrap().code,
            StatusCode::Error as i32
        );
    }

    #[tokio::test]
    async fn exports_the_same_turn_and_related_steps_to_both_destinations() {
        let langfuse = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mlflow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reporter = TraceReporter::new(vec![
            TraceDestination::langfuse(
                &format!("http://{}/proxy/", langfuse.local_addr().unwrap()),
                "public",
                "secret",
            )
            .unwrap(),
            TraceDestination::mlflow(
                &format!("http://{}", mlflow.local_addr().unwrap()),
                "42",
                Some("tracking-token"),
            )
            .unwrap(),
        ])
        .unwrap();

        let (events, (langfuse_headers, langfuse_payload), (mlflow_headers, mlflow_payload)) = tokio::join!(
            run_turn(
                reporter,
                Arc::new(MockLlm),
                "tool:echo private prompt text",
                None,
            ),
            receive(&langfuse, "503 Service Unavailable"),
            receive(&mlflow, "200 OK"),
        );
        assert!(langfuse_headers.starts_with("POST /proxy/api/public/otel/v1/traces HTTP/"));
        assert!(langfuse_headers.contains("authorization: Basic cHVibGljOnNlY3JldA=="));
        assert!(langfuse_headers.contains("x-langfuse-ingestion-version: 4"));
        assert!(mlflow_headers.starts_with("POST /v1/traces HTTP/"));
        assert!(mlflow_headers.contains("x-mlflow-experiment-id: 42"));
        assert!(mlflow_headers.contains("authorization: Bearer tracking-token"));
        assert!(mlflow_headers.contains("content-type: application/x-protobuf"));
        assert_eq!(langfuse_payload, mlflow_payload);
        assert!(!format!("{mlflow_payload:?}").contains("private prompt text"));

        let terminal = events.last().unwrap();
        assert!(matches!(terminal.msg, EventMsg::TurnComplete(_)));
        let [root, model, tool, followup] = spans(&mlflow_payload) else {
            panic!("expected one root and three steps");
        };
        assert!(root.parent_span_id.is_empty());
        assert_eq!(root.status.as_ref().unwrap().code, StatusCode::Ok as i32);
        assert_eq!(
            value(root, "tapestry.outcome"),
            &Value::StringValue("completed".into())
        );
        assert_eq!(root.trace_id.len(), 16);
        assert_eq!(root.span_id.len(), 8);
        for span in [model, tool, followup] {
            assert_eq!(span.trace_id, root.trace_id);
            assert_eq!(span.parent_span_id, root.span_id);
            assert_ne!(span.span_id, root.span_id);
            assert!(span.start_time_unix_nano >= root.start_time_unix_nano);
            assert!(span.end_time_unix_nano >= span.start_time_unix_nano);
            assert!(span.end_time_unix_nano <= root.end_time_unix_nano);
            assert_eq!(
                value(span, "gen_ai.conversation.id"),
                value(root, "gen_ai.conversation.id")
            );
        }
        assert_eq!(
            value(root, "tapestry.submission_id"),
            &Value::StringValue(terminal.id.to_string())
        );
        assert_eq!(
            value(root, "tapestry.turn_id"),
            &Value::StringValue(terminal.turn_id.unwrap().to_string())
        );
        assert_eq!(value(root, "tapestry.total_tokens"), &Value::IntValue(48));
        assert_eq!(
            value(model, "gen_ai.request.model"),
            &Value::StringValue("test-model".into())
        );
        assert_eq!(
            value(model, "gen_ai.usage.input_tokens"),
            &Value::IntValue(12)
        );
        assert_eq!(
            value(tool, "gen_ai.tool.name"),
            &Value::StringValue("echo".into())
        );
        assert_eq!(value(tool, "tapestry.iteration"), &Value::IntValue(0));
        assert_eq!(value(followup, "tapestry.iteration"), &Value::IntValue(1));
        assert!(model.end_time_unix_nano <= tool.start_time_unix_nano);
        assert!(tool.end_time_unix_nano <= followup.start_time_unix_nano);
    }

    #[tokio::test]
    async fn a_saturated_destination_does_not_drop_traces_for_a_healthy_destination() {
        let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let healthy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reporter = TraceReporter::new(vec![
            TraceDestination::langfuse(
                &format!("http://{}", slow.local_addr().unwrap()),
                "pk",
                "sk",
            )
            .unwrap(),
            TraceDestination::mlflow(
                &format!("http://{}", healthy.local_addr().unwrap()),
                "42",
                None,
            )
            .unwrap(),
        ])
        .unwrap();

        let session = SessionId::new();
        let mut unanswered = Vec::new();
        for _ in 0..MAX_PENDING_TRACES {
            let turn = TurnId::new();
            reporter.submit(TurnTrace::new(session, turn, SubmissionId::new()), false);
            let (connection, _) = tokio::time::timeout(EXPORT_TIMEOUT, slow.accept())
                .await
                .unwrap()
                .unwrap();
            unanswered.push(connection);
            let (_, payload) = receive(&healthy, "200 OK").await;
            assert_eq!(
                value(&spans(&payload)[0], "tapestry.turn_id"),
                &Value::StringValue(turn.to_string())
            );
        }

        let overflow = TurnId::new();
        reporter.submit(
            TurnTrace::new(session, overflow, SubmissionId::new()),
            false,
        );
        let (_, payload) = receive(&healthy, "200 OK").await;
        assert_eq!(
            value(&spans(&payload)[0], "tapestry.turn_id"),
            &Value::StringValue(overflow.to_string())
        );
        assert_eq!(reporter.exporters[0].slots.available_permits(), 0);

        drop(unanswered);
        reporter.flush().await;
    }

    #[tokio::test]
    async fn reports_iteration_limit_as_an_unsuccessful_turn() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reporter = TraceReporter::new(vec![TraceDestination::mlflow(
            &format!("http://{}", listener.local_addr().unwrap()),
            "42",
            None,
        )
        .unwrap()])
        .unwrap();
        let (events, (_, payload)) = tokio::join!(
            run_turn(reporter, Arc::new(MockLlm), "tool:echo hello", Some(1)),
            receive(&listener, "200 OK"),
        );
        let EventMsg::TurnComplete(complete) = &events.last().unwrap().msg else {
            panic!("expected a completed turn event");
        };
        assert!(matches!(
            complete.finish_reason,
            FinishReason::ExceedMaxIters
        ));
        let [root, steps @ ..] = spans(&payload) else {
            panic!("expected at least a root span");
        };
        let outcome = Value::StringValue("exceed_max_iters".into());
        assert_eq!(value(root, "tapestry.finish_reason"), &outcome);
        assert_eq!(value(root, "tapestry.outcome"), &outcome);
        assert_eq!(root.status.as_ref().unwrap().code, StatusCode::Error as i32);
        assert_eq!(steps.len(), 3);
        assert!(steps
            .iter()
            .all(|span| span.status.as_ref().unwrap().code == StatusCode::Ok as i32));
    }

    struct FailingModel;

    #[async_trait]
    impl Llm for FailingModel {
        async fn complete(&self, _: ModelRequest) -> Result<ModelResponse, CoreError> {
            Err(CoreError::Model("private upstream error".into()))
        }
    }

    #[tokio::test]
    async fn exports_failed_model_and_turn_without_error_contents() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reporter = TraceReporter::new(vec![TraceDestination::mlflow(
            &format!("http://{}", listener.local_addr().unwrap()),
            "42",
            None,
        )
        .unwrap()])
        .unwrap();
        let (events, (_, payload)) = tokio::join!(
            run_turn(reporter, Arc::new(FailingModel), "hello", None),
            receive(&listener, "200 OK"),
        );
        assert!(matches!(events.last().unwrap().msg, EventMsg::Error(_)));
        let [root, model] = spans(&payload) else {
            panic!("expected a root and a model step");
        };
        for span in [root, model] {
            assert_eq!(span.status.as_ref().unwrap().code, StatusCode::Error as i32);
        }
        assert_eq!(
            value(root, "tapestry.outcome"),
            &Value::StringValue("error".into())
        );
        assert!(!format!("{payload:?}").contains("private upstream error"));
    }

    #[test]
    fn requires_https_for_authenticated_remote_destinations() {
        let remote_http = "http://trace.example.com";
        assert!(TraceDestination::langfuse(remote_http, "public", "secret").is_err());
        assert!(TraceDestination::mlflow(remote_http, "42", Some("token")).is_err());
        assert!(TraceDestination::mlflow(remote_http, "42", None).is_ok());
        for allowed in [
            "https://trace.example.com",
            "http://localhost:5000",
            "http://127.0.0.1:5000",
            "http://[::1]:5000",
        ] {
            assert!(TraceDestination::langfuse(allowed, "public", "secret").is_ok());
            assert!(TraceDestination::mlflow(allowed, "42", Some("token")).is_ok());
        }
    }

    #[test]
    fn validates_explicit_destinations() {
        for invalid in [
            "file:///tmp",
            "http://user:password@localhost",
            "http://localhost?key=secret",
            "http://localhost#section",
        ] {
            assert!(TraceDestination::langfuse(invalid, "public", "secret").is_err());
        }
        assert!(TraceDestination::langfuse("http://localhost", "public", "").is_err());
        assert!(TraceDestination::mlflow("http://localhost", "", None).is_err());
        assert!(TraceDestination::mlflow("http://localhost", "42", Some("bad\ntoken")).is_err());
        assert!(TraceReporter::new(vec![]).is_err());
    }
}
