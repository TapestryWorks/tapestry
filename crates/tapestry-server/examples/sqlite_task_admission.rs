//! Offline SQLite admission/reopen demonstration; no model or tools run.

use tapestry_protocol::{SessionId, TurnId};
use tapestry_server::{
    AdmissionResult, SqliteTaskAdmissionStore, TaskAdmission, TaskAdmissionStore, TaskFingerprint,
    TaskKey, TaskPhase, TaskSignal,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("runtime.db");
    let request = TaskAdmission {
        key: TaskKey {
            namespace: "demo/verified-principal".into(),
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
        },
        fingerprint: TaskFingerprint::from_canonical_bytes(b"demo request"),
        config_revision: "demo-v1".into(),
    };
    let store = SqliteTaskAdmissionStore::open(&path, "demo-events-generation").await?;
    assert!(matches!(
        store.admit(request.clone()).await?,
        AdmissionResult::Created(_)
    ));
    let running = store
        .transition(&request.key, 0, TaskSignal::Started)
        .await?;
    let pending = store
        .transition(&request.key, running.revision, TaskSignal::RequestCancel)
        .await?;
    drop(store);
    let store = SqliteTaskAdmissionStore::open(&path, "demo-events-generation").await?;
    assert_eq!(store.get(&request.key).await?, Some(pending.clone()));
    assert_eq!(
        store.admit(request.clone()).await?,
        AdmissionResult::Existing(pending.clone())
    );
    let candidates = store.unfinished(&request.key.namespace, None, 10).await?;
    assert_eq!(candidates, vec![pending.clone()]);
    println!(
        "reopened task: {:?}; duplicate admission did not create a task",
        pending.phase
    );
    let closed = store
        .transition(
            &request.key,
            pending.revision,
            TaskSignal::RequireReconciliation,
        )
        .await?;
    assert_eq!(closed.phase, TaskPhase::ReconciliationRequired);
    println!(
        "unknown outcome: {:?}; not automatically dispatched",
        closed.phase
    );
    Ok(())
}
