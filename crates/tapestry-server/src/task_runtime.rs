//! Protocol-neutral lifecycle policy for a future durable task coordinator.
//!
//! This is a pure transition contract, not a worker, persistence layer or
//! authorization boundary. A coordinator must verify event and cleanup
//! evidence and persist the accepted transition atomically before publishing
//! it. Existing native and A2A routes do not use this contract yet.

mod admission;
mod sqlite;

pub use admission::{
    AdmissionResult, InMemoryTaskAdmissionStore, TaskAdmission, TaskAdmissionStore,
    TaskFingerprint, TaskKey, TaskRecord, TaskStoreError,
};
pub use sqlite::SqliteTaskAdmissionStore;
use serde::{Deserialize, Serialize};

/// Durable control-plane phase; cancellation intent is deliberately nonterminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    Admitted,
    Running,
    CancelRequested,
    Completed,
    Failed,
    Canceled,
    ReconciliationRequired,
}

/// A coordinator signal. Confirmed outcomes must only be sent after validating
/// the matching execution evidence; the pure policy cannot establish proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSignal {
    Started,
    RequestCancel,
    ConfirmCompleted,
    ConfirmFailed,
    ConfirmCanceled,
    RequireReconciliation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskTransitionError {
    pub phase: TaskPhase,
    pub signal: TaskSignal,
}

impl std::fmt::Display for TaskTransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid task transition: {:?} + {:?}",
            self.phase, self.signal
        )
    }
}

impl std::error::Error for TaskTransitionError {}

impl TaskPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Canceled | Self::ReconciliationRequired
        )
    }

    /// Apply one signal. Terminal outcomes cannot be replaced by another
    /// outcome. Repeated cancellation and duplicate confirmed outcomes are
    /// idempotent. A canceled task is never inferred from cancel intent.
    pub fn apply(self, signal: TaskSignal) -> Result<Self, TaskTransitionError> {
        use TaskPhase::*;
        use TaskSignal::*;

        let next = match (self, signal) {
            (Admitted, Started) => Running,
            (Running, Started) => Running,
            (Admitted | Running | CancelRequested, RequestCancel) => CancelRequested,
            (Running | CancelRequested | Completed, ConfirmCompleted) => Completed,
            (Admitted | Running | CancelRequested | Failed, ConfirmFailed) => Failed,
            (CancelRequested | Canceled, ConfirmCanceled) => Canceled,
            (
                Admitted | Running | CancelRequested | ReconciliationRequired,
                RequireReconciliation,
            ) => ReconciliationRequired,
            (phase, RequestCancel) if phase.is_terminal() => phase,
            _ => {
                return Err(TaskTransitionError {
                    phase: self,
                    signal,
                })
            }
        };
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::{TaskPhase::*, TaskSignal::*};

    #[test]
    fn completion_can_win_a_cancellation_race() {
        let phase = Admitted.apply(Started).unwrap();
        assert_eq!(phase, Running);
        let phase = phase.apply(RequestCancel).unwrap();
        assert_eq!(phase, CancelRequested);
        assert!(!phase.is_terminal());
        assert_eq!(phase.apply(RequestCancel).unwrap(), phase);
        let phase = phase.apply(ConfirmCompleted).unwrap();
        assert_eq!(phase, Completed);
        assert_eq!(phase.apply(RequestCancel).unwrap(), Completed);
        assert_eq!(phase.apply(ConfirmCompleted).unwrap(), Completed);
        assert!(phase.apply(ConfirmCanceled).is_err());
    }

    #[test]
    fn unknown_side_effect_is_not_canceled_or_restarted() {
        let phase = Running.apply(RequestCancel).unwrap();
        let phase = phase.apply(RequireReconciliation).unwrap();
        assert_eq!(phase, ReconciliationRequired);
        assert!(phase.is_terminal());
        assert!(phase.apply(Started).is_err());
        assert!(phase.apply(ConfirmCompleted).is_err());
        assert!(phase.apply(ConfirmCanceled).is_err());
        assert_eq!(phase.apply(RequestCancel).unwrap(), phase);
    }

    #[test]
    fn cancel_before_dispatch_stays_pending_until_confirmed() {
        assert!(Admitted.apply(ConfirmCanceled).is_err());
        let phase = Admitted.apply(RequestCancel).unwrap();
        assert!(phase.apply(Started).is_err());
        let phase = phase.apply(ConfirmCanceled).unwrap();
        assert_eq!(phase, Canceled);
        assert!(phase.is_terminal());
        assert_eq!(phase.apply(ConfirmCanceled).unwrap(), phase);
    }

    #[test]
    fn terminals_are_immutable_for_every_signal() {
        let signals = [
            Started,
            RequestCancel,
            ConfirmCompleted,
            ConfirmFailed,
            ConfirmCanceled,
            RequireReconciliation,
        ];
        for phase in [Completed, Failed, Canceled, ReconciliationRequired] {
            for signal in signals {
                if let Ok(next) = phase.apply(signal) {
                    assert_eq!(next, phase);
                }
            }
            let json = serde_json::to_string(&phase).unwrap();
            assert_eq!(
                serde_json::from_str::<super::TaskPhase>(&json).unwrap(),
                phase
            );
        }
    }
}
