#![cfg(unix)]
use std::{path::Path, sync::Arc, time::Duration};
use tapestry_agent_codex::CodexAgent;
use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, EventStore, ExternalAgentLoop, InMemoryEventStore,
    MockLlm, NewEvent, SqliteEventStore, TurnRequest,
};
use tapestry_protocol::{
    Event, EventMsg, ExternalAgentBindingEvent, SessionId, SubmissionId, TokenUsage, ToolCallStatus,
};
fn mock_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_app_server.py")
}
async fn build(cwd: &Path) -> Arc<AgentEngine> {
    let backend = CodexAgent::new(mock_path(), cwd, "test")
        .unwrap()
        .timeouts(Duration::from_secs(3), Duration::from_secs(10))
        .unwrap();
    AgentEngine::builder(Arc::new(MockLlm))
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
        .await
        .unwrap()
}
async fn run(
    engine: &Arc<AgentEngine>,
    store: Arc<dyn EventStore>,
    session: Option<SessionId>,
    input: &str,
    profile: Option<&str>,
) -> (SessionId, Vec<Event>) {
    let mut req = TurnRequest::new(input, store);
    req.profile = profile.map(str::to_owned);
    req.session_id = session;
    let mut exec = engine.start_turn(req).await.unwrap();
    let id = exec.submission_id;
    let events = exec.events().collect_events_for(id).await.unwrap();
    exec.wait().await.unwrap();
    (exec.session_id, events)
}
#[tokio::test]
async fn optional_backend_resumes_and_never_runs_internal_model() {
    let dir = tempfile::tempdir().unwrap();
    let engine = build(dir.path()).await;
    let db = dir.path().join("events.sqlite");
    let store = Arc::new(SqliteEventStore::open(&db).await.unwrap());
    let (_, react) = run(&engine, store.clone(), None, "hello", None).await;
    assert!(react
        .iter()
        .any(|e| matches!(e.msg, EventMsg::ModelRequestStarted(_))));
    let (session, first) = run(&engine, store.clone(), None, "first", Some("coding")).await;
    let reservation = first
        .iter()
        .position(|e| matches!(e.msg, EventMsg::ExternalAgentBinding(_)) && e.turn_id.is_none())
        .unwrap();
    let started = first
        .iter()
        .position(|e| matches!(e.msg, EventMsg::TurnStarted(_)))
        .unwrap();
    assert!(reservation < started);
    assert!(!first
        .iter()
        .any(|e| matches!(e.msg, EventMsg::ModelRequestStarted(_))));
    assert_eq!(
        first
            .iter()
            .filter(|e| matches!(e.msg, EventMsg::ToolCallBegin(_)))
            .count(),
        1
    );
    assert_eq!(
        first
            .iter()
            .filter(|e| matches!(&e.msg, EventMsg::AssistantMessage(m) if m.content.is_some()))
            .count(),
        1
    );
    assert!(first
        .iter()
        .any(|e| matches!(&e.msg,EventMsg::TokenCount(u) if u.usage.total_tokens()==13)));
    drop(store);
    let store = Arc::new(SqliteEventStore::open(&db).await.unwrap());
    let engine = build(dir.path()).await; // new engine, event store and remote child
    let (_, second) = run(
        &engine,
        store.clone(),
        Some(session),
        "second",
        Some("coding"),
    )
    .await;
    assert!(!second
        .iter()
        .any(|e| matches!(e.msg, EventMsg::ToolCallBegin(_))));
    assert!(second
        .iter()
        .any(|e| matches!(&e.msg,EventMsg::TokenCount(u) if u.usage.total_tokens()==13)));
    let mut req = TurnRequest::new("switch", store);
    req.session_id = Some(session);
    assert!(engine.start_turn(req).await.is_err());
}
#[tokio::test]
async fn cancel_waits_for_external_terminal_and_missing_tool_result_is_not_invented() {
    let dir = tempfile::tempdir().unwrap();
    let engine = build(dir.path()).await;
    let store = Arc::new(InMemoryEventStore::new());
    let mut req = TurnRequest::new("wait", store);
    req.profile = Some("coding".into());
    let mut exec = engine.start_turn(req).await.unwrap();
    let id = exec.submission_id;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), exec.events().next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if matches!(event.msg, EventMsg::ToolCallBegin(_)) {
            break;
        }
    }
    exec.cancel();
    let tail = exec.events().collect_events_for(id).await.unwrap();
    exec.wait().await.unwrap();
    assert!(tail
        .iter()
        .any(|e| matches!(e.msg, EventMsg::TurnAborted(_))));
    assert!(!tail
        .iter()
        .any(|e| matches!(e.msg, EventMsg::ToolCallEnd(_) | EventMsg::TurnComplete(_))));
}
#[tokio::test]
async fn uncertain_outcome_blocks_retry_and_approval_fails_closed() {
    for prompt in ["eof", "approval", "unclosed"] {
        let dir = tempfile::tempdir().unwrap();
        let engine = build(dir.path()).await;
        let store = Arc::new(InMemoryEventStore::new());
        let mut req = TurnRequest::new(prompt, store.clone());
        req.profile = Some("coding".into());
        let mut exec = engine.start_turn(req).await.unwrap();
        let id = exec.submission_id;
        let events = exec.events().collect_events_for(id).await.unwrap();
        assert!(events.iter().any(|e| matches!(e.msg, EventMsg::Error(_))));
        assert!(exec.wait().await.is_err());
        let mut req = TurnRequest::new("first", store.clone());
        req.profile = Some("coding".into());
        req.session_id = Some(exec.session_id);
        assert!(engine.start_turn(req).await.is_err());
    }
}

#[tokio::test]
async fn policy_mismatch_and_internal_filters_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("unsafe-policy"), "").unwrap();
    let engine = build(dir.path()).await;
    let store = Arc::new(InMemoryEventStore::new());
    let mut req = TurnRequest::new("first", store.clone());
    req.profile = Some("coding".into());
    let mut exec = engine.start_turn(req).await.unwrap();
    let id = exec.submission_id;
    let events = exec.events().collect_events_for(id).await.unwrap();
    assert!(events.iter().any(|e| matches!(e.msg, EventMsg::Error(_))));
    assert!(exec.wait().await.is_err());
    assert!(!dir.path().join("fixture-state.json").exists());
    let mut config = (*engine.config()).clone();
    config
        .agents
        .get_mut("coding")
        .unwrap()
        .tool_filters
        .deny
        .push("*".into());
    engine.update_config(config).unwrap();
    let mut req = TurnRequest::new("first", store);
    req.profile = Some("coding".into());
    assert!(engine.start_turn(req).await.is_err());
}

#[tokio::test]
async fn cancel_rpc_protocol_errors_fail_closed_even_with_later_terminal() {
    for prompt in ["cancel-approval", "cancel-malformed"] {
        let dir = tempfile::tempdir().unwrap();
        let engine = build(dir.path()).await;
        let store = Arc::new(InMemoryEventStore::new());
        let mut req = TurnRequest::new(prompt, store.clone());
        req.profile = Some("coding".into());
        let mut exec = engine.start_turn(req).await.unwrap();
        let id = exec.submission_id;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), exec.events().next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if matches!(event.msg, EventMsg::ToolCallEnd(_)) {
                break;
            }
        }
        exec.cancel();
        let tail = exec.events().collect_events_for(id).await.unwrap();
        assert!(tail.iter().any(|e| matches!(e.msg, EventMsg::Error(_))));
        assert!(!tail
            .iter()
            .any(|e| matches!(e.msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))));
        assert!(exec.wait().await.is_err());
        let mut retry = TurnRequest::new("first", store);
        retry.session_id = Some(exec.session_id);
        retry.profile = Some("coding".into());
        assert!(engine.start_turn(retry).await.is_err());
    }
}

#[tokio::test]
async fn cancel_rpc_rejection_can_race_a_verified_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let engine = build(dir.path()).await;
    let store = Arc::new(InMemoryEventStore::new());
    let mut req = TurnRequest::new("cancel-rejected", store);
    req.profile = Some("coding".into());
    let mut exec = engine.start_turn(req).await.unwrap();
    let id = exec.submission_id;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), exec.events().next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if matches!(event.msg, EventMsg::ToolCallBegin(_)) {
            break;
        }
    }
    exec.cancel();
    let tail = exec.events().collect_events_for(id).await.unwrap();
    assert!(tail
        .iter()
        .any(|e| matches!(e.msg, EventMsg::TurnAborted(_))));
    exec.wait().await.unwrap();
}

#[tokio::test]
async fn structured_tool_results_and_search_completion_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let engine = build(dir.path()).await;
    let store = Arc::new(InMemoryEventStore::new());
    let (_, events) = run(&engine, store, None, "tools", Some("coding")).await;
    let results: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.msg {
            EventMsg::ToolCallEnd(end) => Some(&end.result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 5);
    let find = |id: &str| {
        results
            .iter()
            .find(|result| result.call_id.as_str().ends_with(id))
            .copied()
            .unwrap()
    };
    assert_eq!(find("mcp-ok").status, ToolCallStatus::Completed);
    assert!(find("mcp-ok").output.contains("mcp-result"));
    assert_eq!(find("mcp-error").status, ToolCallStatus::Failed);
    assert!(find("mcp-error").output.contains("lookup-error"));
    assert_eq!(find("dynamic").status, ToolCallStatus::Completed);
    assert!(find("dynamic").output.contains("dynamic-result"));
    assert_eq!(find(":search").status, ToolCallStatus::Completed);
    assert!(find(":search").output.contains("fixture-query"));
    assert_eq!(find("search-snapshot").status, ToolCallStatus::Completed);
    assert!(events.iter().any(|e| {
        matches!(&e.msg, EventMsg::ToolCallBegin(call)
            if call.arguments["query"] == "snapshot-query")
    }));
}

#[tokio::test]
async fn explicit_unsupported_settings_are_rejected_even_at_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let engine = build(dir.path()).await;
    let store = Arc::new(InMemoryEventStore::new());
    for settings in [
        tapestry_protocol::SessionSettings {
            include_time_context: Some(true),
            ..Default::default()
        },
        tapestry_protocol::SessionSettings {
            include_time_context: Some(false),
            ..Default::default()
        },
        tapestry_protocol::SessionSettings {
            model: Some("mock-model".into()),
            ..Default::default()
        },
        tapestry_protocol::SessionSettings {
            max_tool_iterations: Some(8),
            ..Default::default()
        },
    ] {
        let mut req = TurnRequest::new("first", store.clone());
        req.profile = Some("coding".into());
        req.settings = settings;
        assert!(engine.start_turn(req).await.is_err());
    }
    let mut config = (*engine.config()).clone();
    config
        .agents
        .get_mut("coding")
        .unwrap()
        .include_time_context = Some(true);
    engine.update_config(config).unwrap();
    let mut req = TurnRequest::new("first", store);
    req.profile = Some("coding".into());
    assert!(engine.start_turn(req).await.is_err());
}

#[tokio::test]
async fn first_session_reservation_survives_interrupted_admission() {
    let dir = tempfile::tempdir().unwrap();
    let engine = build(dir.path()).await;
    let store = Arc::new(InMemoryEventStore::new());
    let session = SessionId::new();
    let backend = CodexAgent::new(mock_path(), dir.path(), "test").unwrap();
    // Simulate a process stopping after configuration's reservation but
    // before TurnStarted. No remote thread or action has been created.
    store
        .append(
            session,
            NewEvent {
                id: SubmissionId::new(),
                turn_id: None,
                timestamp_ms: 0,
                msg: EventMsg::ExternalAgentBinding(ExternalAgentBindingEvent {
                    kind: "codex".into(),
                    backend_id: backend.identity().to_owned(),
                    thread_id: None,
                    external_turn_id: None,
                    cumulative_usage: Some(TokenUsage::default()),
                }),
            },
        )
        .await
        .unwrap();

    let mut req = TurnRequest::new("switch", store.clone());
    req.session_id = Some(session);
    assert!(engine.start_turn(req).await.is_err());
    let (_, events) = run(&engine, store, Some(session), "first", Some("coding")).await;
    assert!(events
        .iter()
        .any(|e| matches!(e.msg, EventMsg::TurnComplete(_))));
}
