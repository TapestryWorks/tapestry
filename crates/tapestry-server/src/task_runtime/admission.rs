//! Atomic admission and compare-and-set lifecycle storage contract.
//!
//! The namespace and canonical fingerprint input must be assembled by a trusted
//! coordinator from the effective request and non-secret configuration. This
//! store is in-memory only; it does not authorize callers or persist execution.

use std::{collections::HashMap, sync::Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tapestry_protocol::{SessionId, TurnId};

use super::{TaskPhase, TaskSignal, TaskTransitionError};

/// Scoped key. The namespace must encode trusted agent/principal identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskKey {
    pub namespace: String,
    pub session_id: SessionId,
    pub turn_id: TurnId,
}

/// Versioned digest of the immutable canonical, non-secret request inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFingerprint([u8; 32]);

impl TaskFingerprint {
    /// The caller is responsible for deterministic canonicalization, including
    /// every execution-affecting field. Never include raw credentials.
    pub fn from_canonical_bytes(bytes: &[u8]) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"tapestry-task-admission-v1\0");
        digest.update(bytes);
        Self(digest.finalize().into())
    }
}

/// Immutable admission data. The configuration revision is an opaque,
/// non-secret compatibility reference supplied by the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAdmission {
    pub key: TaskKey,
    pub fingerprint: TaskFingerprint,
    pub config_revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub admission: TaskAdmission,
    pub phase: TaskPhase,
    pub revision: u64,
}

/// Only Created authorizes the coordinator to attempt first dispatch;
/// execution still requires the normal engine session lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionResult {
    Created(TaskRecord),
    Existing(TaskRecord),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStoreError {
    InvalidAdmission,
    InvalidQuery,
    IncompatibleDatabase,
    Conflict,
    NotFound,
    StaleRevision,
    InvalidTransition(TaskTransitionError),
    Unavailable,
}

impl std::fmt::Display for TaskStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidAdmission => f.write_str("invalid task admission"),
            Self::InvalidQuery => f.write_str("invalid task query"),
            Self::IncompatibleDatabase => f.write_str("incompatible task database"),
            Self::Conflict => f.write_str("task key already has different admission data"),
            Self::NotFound => f.write_str("task not found"),
            Self::StaleRevision => f.write_str("stale task revision"),
            Self::InvalidTransition(error) => std::fmt::Display::fmt(error, f),
            Self::Unavailable => f.write_str("task store unavailable"),
        }
    }
}

impl std::error::Error for TaskStoreError {}

/// Control-plane storage port. Implementations must atomically compare and
/// insert admissions, and compare revisions before accepting transitions.
/// The event journal remains the authority for execution evidence; a caller
/// must validate that evidence before supplying a confirm signal.
#[async_trait]
pub trait TaskAdmissionStore: Send + Sync {
    async fn admit(&self, admission: TaskAdmission) -> Result<AdmissionResult, TaskStoreError>;

    async fn get(&self, key: &TaskKey) -> Result<Option<TaskRecord>, TaskStoreError>;

    async fn transition(
        &self,
        key: &TaskKey,
        expected_revision: u64,
        signal: TaskSignal,
    ) -> Result<TaskRecord, TaskStoreError>;
}

/// Single-process reference implementation; no crash recovery guarantees.
#[derive(Default)]
pub struct InMemoryTaskAdmissionStore {
    records: Mutex<HashMap<TaskKey, TaskRecord>>,
}

#[async_trait]
impl TaskAdmissionStore for InMemoryTaskAdmissionStore {
    async fn admit(&self, admission: TaskAdmission) -> Result<AdmissionResult, TaskStoreError> {
        if admission.key.namespace.trim().is_empty() || admission.config_revision.trim().is_empty()
        {
            return Err(TaskStoreError::InvalidAdmission);
        }
        let mut records = self
            .records
            .lock()
            .map_err(|_| TaskStoreError::Unavailable)?;
        if let Some(existing) = records.get(&admission.key) {
            if existing.admission != admission {
                return Err(TaskStoreError::Conflict);
            }
            return Ok(AdmissionResult::Existing(existing.clone()));
        }
        let record = TaskRecord {
            admission,
            phase: TaskPhase::Admitted,
            revision: 0,
        };
        records.insert(record.admission.key.clone(), record.clone());
        Ok(AdmissionResult::Created(record))
    }

    async fn get(&self, key: &TaskKey) -> Result<Option<TaskRecord>, TaskStoreError> {
        let records = self
            .records
            .lock()
            .map_err(|_| TaskStoreError::Unavailable)?;
        Ok(records.get(key).cloned())
    }

    async fn transition(
        &self,
        key: &TaskKey,
        expected_revision: u64,
        signal: TaskSignal,
    ) -> Result<TaskRecord, TaskStoreError> {
        let mut records = self
            .records
            .lock()
            .map_err(|_| TaskStoreError::Unavailable)?;
        let record = records.get_mut(key).ok_or(TaskStoreError::NotFound)?;
        if record.revision != expected_revision {
            return Err(TaskStoreError::StaleRevision);
        }
        let phase = record
            .phase
            .apply(signal)
            .map_err(TaskStoreError::InvalidTransition)?;
        if phase != record.phase {
            let revision = record
                .revision
                .checked_add(1)
                .ok_or(TaskStoreError::Unavailable)?;
            record.phase = phase;
            record.revision = revision;
        }
        Ok(record.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admission() -> TaskAdmission {
        TaskAdmission {
            key: TaskKey {
                namespace: "native/agent/alice".into(),
                session_id: SessionId::new(),
                turn_id: TurnId::new(),
            },
            fingerprint: TaskFingerprint::from_canonical_bytes(b"immutable request"),
            config_revision: "config-v1".into(),
        }
    }

    #[tokio::test]
    async fn concurrent_duplicate_admits_only_one_dispatch() {
        let store = InMemoryTaskAdmissionStore::default();
        let admission = admission();
        let (first, second) = tokio::join!(
            store.admit(admission.clone()),
            store.admit(admission.clone())
        );
        let results = [first.unwrap(), second.unwrap()];
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, AdmissionResult::Created(_)))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, AdmissionResult::Existing(_)))
                .count(),
            1
        );
        let mut different = admission.clone();
        different.fingerprint = TaskFingerprint::from_canonical_bytes(b"other request");
        assert_eq!(store.admit(different).await, Err(TaskStoreError::Conflict));
        let mut different = admission.clone();
        different.config_revision = "config-v2".into();
        assert_eq!(store.admit(different).await, Err(TaskStoreError::Conflict));
        let mut key = admission.key.clone();
        key.namespace = "native/agent/bob".into();
        assert_eq!(store.get(&key).await.unwrap(), None);
    }

    #[tokio::test]
    async fn stale_transition_cannot_overwrite_verified_state() {
        let store = InMemoryTaskAdmissionStore::default();
        let admission = admission();
        let key = admission.key.clone();
        store.admit(admission.clone()).await.unwrap();
        let started = store
            .transition(&key, 0, TaskSignal::Started)
            .await
            .unwrap();
        assert_eq!(started.revision, 1);
        let cancel = store
            .transition(&key, 1, TaskSignal::RequestCancel)
            .await
            .unwrap();
        assert_eq!(cancel.phase, TaskPhase::CancelRequested);
        assert_eq!(cancel.revision, 2);
        assert_eq!(
            store.transition(&key, 1, TaskSignal::ConfirmCanceled).await,
            Err(TaskStoreError::StaleRevision)
        );
        let completed = store
            .transition(&key, 2, TaskSignal::ConfirmCompleted)
            .await
            .unwrap();
        assert_eq!(completed.phase, TaskPhase::Completed);
        assert_eq!(completed.revision, 3);
        assert_eq!(
            store.admit(admission).await.unwrap(),
            AdmissionResult::Existing(completed.clone())
        );
        assert_eq!(
            store
                .transition(&key, 3, TaskSignal::RequestCancel)
                .await
                .unwrap(),
            completed
        );
    }
}
