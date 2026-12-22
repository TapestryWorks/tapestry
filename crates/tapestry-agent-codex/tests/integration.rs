#![cfg(unix)]
use std::{path::Path, sync::Arc, time::Duration};
use tapestry_agent_codex::CodexAgent;
use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, EventStore, InMemoryEventStore, MockLlm,
    SqliteEventStore, TurnRequest,
};
use tapestry_protocol::{Event, EventMsg, SessionId};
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
