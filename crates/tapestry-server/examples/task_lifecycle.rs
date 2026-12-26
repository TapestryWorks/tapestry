//! Offline demonstration of the protocol-neutral task lifecycle policy.

use tapestry_protocol::{SessionId, TurnId};
use tapestry_server::{
    AdmissionResult, InMemoryTaskAdmissionStore, TaskAdmission, TaskAdmissionStore, TaskFingerprint,
    TaskKey, TaskPhase, TaskSignal,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = InMemoryTaskAdmissionStore::default();
    let admission = TaskAdmission {
        key: TaskKey {
            namespace: "demo-agent/demo-principal".into(),
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
        },
        fingerprint: TaskFingerprint::from_canonical_bytes(b"demo request"),
        config_revision: "demo-v1".into(),
    };
    assert!(matches!(
        store.admit(admission.clone()).await?,
        AdmissionResult::Created(_)
    ));
    assert!(matches!(
        store.admit(admission.clone()).await?,
        AdmissionResult::Existing(_)
    ));
    let running = store
        .transition(&admission.key, 0, TaskSignal::Started)
        .await?;
    let requested = store
        .transition(&admission.key, running.revision, TaskSignal::RequestCancel)
        .await?;
    let done = store
        .transition(
            &admission.key,
            requested.revision,
            TaskSignal::ConfirmCompleted,
        )
        .await?;
    assert_eq!(done.phase, TaskPhase::Completed);
    println!(
        "duplicate admission returned existing task; revision {}",
        done.revision
    );
    let phase = TaskPhase::Admitted.apply(TaskSignal::Started)?;
    let phase = phase.apply(TaskSignal::RequestCancel)?;
    assert!(!phase.is_terminal());
    let confirmed = phase.apply(TaskSignal::ConfirmCompleted)?;
    assert_eq!(confirmed, TaskPhase::Completed);
    println!("cancel requested; verified completion wins: {confirmed:?}");

    let uncertain = phase.apply(TaskSignal::RequireReconciliation)?;
    assert_eq!(uncertain, TaskPhase::ReconciliationRequired);
    assert!(uncertain.apply(TaskSignal::Started).is_err());
    println!("unknown effect: {uncertain:?}; restart rejected");
    Ok(())
}
