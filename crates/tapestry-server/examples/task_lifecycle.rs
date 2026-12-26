//! Offline demonstration of the protocol-neutral task lifecycle policy.

use tapestry_server::{TaskPhase, TaskSignal};

fn main() -> Result<(), Box<dyn std::error::Error>> {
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
