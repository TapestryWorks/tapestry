//! Persistent task control-plane records; does not authorize or dispatch work.

use std::{
    fs::OpenOptions,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::{
    AdmissionResult, TaskAdmission, TaskAdmissionStore, TaskKey, TaskPhase, TaskRecord, TaskSignal,
    TaskStoreError,
};

const SCHEMA_VERSION: i64 = 1;
const MAX_PAGE_SIZE: usize = 200;

/// Dedicated SQLite admission store. Each mutation runs in an immediate
/// transaction on a blocking worker. The event generation must be provided by
/// a trusted coordinator; this store alone does not verify event witnesses.
pub struct SqliteTaskAdmissionStore {
    connection: Arc<Mutex<Connection>>,
}

impl SqliteTaskAdmissionStore {
    /// Open a dedicated persistent DB, binding it to a non-secret event store
    /// generation identifier. Refuse unrelated databases and unknown schemas.
    pub async fn open(
        path: impl AsRef<Path>,
        event_generation: impl Into<String>,
    ) -> Result<Self, TaskStoreError> {
        let path = path.as_ref().to_owned();
        let generation = event_generation.into();
        if path.as_os_str().is_empty()
            || path.as_os_str() == ":memory:"
            || generation.trim().is_empty()
        {
            return Err(TaskStoreError::InvalidAdmission);
        }
        tokio::task::spawn_blocking(move || {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => drop(file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(TaskStoreError::Unavailable),
            }
            let canonical = path.canonicalize().map_err(unavailable)?;
            if !canonical.metadata().map_err(unavailable)?.is_file() {
                return Err(TaskStoreError::Unavailable);
            }
            let mut connection = Connection::open(canonical).map_err(unavailable)?;
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(unavailable)?;
            connection
                .execute_batch("PRAGMA synchronous=FULL;")
                .map_err(unavailable)?;
            initialize(&mut connection, &generation)?;
            Ok(Self {
                connection: Arc::new(Mutex::new(connection)),
            })
        })
        .await
        .map_err(unavailable)?
    }

    async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Connection) -> Result<T, TaskStoreError> + Send + 'static,
    ) -> Result<T, TaskStoreError> {
        let connection = self.connection.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = connection.lock().map_err(unavailable)?;
            action(&mut connection)
        })
        .await
        .map_err(unavailable)?
    }

    /// Bounded keyset scan of nonterminal records in one trusted namespace.
    /// A scan returns recovery candidates only, never authorization to resume.
    /// Use the last returned key as the next exclusive cursor; an empty page
    /// means caught up. Concurrent writes can change later pages.
    pub async fn unfinished(
        &self,
        namespace: &str,
        after: Option<&TaskKey>,
        limit: usize,
    ) -> Result<Vec<TaskRecord>, TaskStoreError> {
        if namespace.trim().is_empty()
            || !(1..=MAX_PAGE_SIZE).contains(&limit)
            || after.is_some_and(|key| key.namespace != namespace)
        {
            return Err(TaskStoreError::InvalidQuery);
        }
        let namespace = namespace.to_owned();
        let (session, turn) = after
            .map(|key| (key.session_id.to_string(), key.turn_id.to_string()))
            .unwrap_or_default();
        self.run(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT session_id, turn_id, admission, phase, revision FROM runtime_tasks
                     WHERE namespace=?1 AND (session_id, turn_id) > (?2, ?3)
                     AND phase IN ('admitted','running','cancel_requested')
                     ORDER BY session_id, turn_id LIMIT ?4",
                )
                .map_err(unavailable)?;
            let mut rows = statement
                .query(params![namespace, session, turn, limit as i64])
                .map_err(unavailable)?;
            let mut result = Vec::new();
            while let Some(row) = rows.next().map_err(unavailable)? {
                let session_id: String = row.get(0).map_err(unavailable)?;
                let turn_id: String = row.get(1).map_err(unavailable)?;
                let record = decode(
                    row.get(2).map_err(unavailable)?,
                    row.get(3).map_err(unavailable)?,
                    row.get(4).map_err(unavailable)?,
                )?;
                let key = &record.admission.key;
                if key.namespace != namespace
                    || key.session_id.to_string() != session_id
                    || key.turn_id.to_string() != turn_id
                    || record.phase.is_terminal()
                {
                    return Err(TaskStoreError::Unavailable);
                }
                result.push(record);
            }
            Ok(result)
        })
        .await
    }
}

fn unavailable<T>(_: T) -> TaskStoreError {
    TaskStoreError::Unavailable
}

fn initialize(connection: &mut Connection, generation: &str) -> Result<(), TaskStoreError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(unavailable)?;
    let version: i64 = transaction
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(unavailable)?;
    if version == 0 {
        let objects: i64 = transaction
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
            .map_err(unavailable)?;
        if objects != 0 {
            return Err(TaskStoreError::IncompatibleDatabase);
        }
        transaction
            .execute_batch(
                "CREATE TABLE runtime_identity (
                    id INTEGER PRIMARY KEY CHECK(id=1),
                    event_generation TEXT NOT NULL
                 );
                 CREATE TABLE runtime_tasks (
                    namespace TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    turn_id TEXT NOT NULL,
                    admission TEXT NOT NULL,
                    phase TEXT NOT NULL CHECK(phase IN (
                        'admitted','running','cancel_requested','completed',
                        'failed','canceled','reconciliation_required'
                    )),
                    revision INTEGER NOT NULL CHECK(revision >= 0),
                    PRIMARY KEY(namespace, session_id, turn_id)
                 ) WITHOUT ROWID;
                 PRAGMA user_version=1;",
            )
            .map_err(unavailable)?;
        transaction
            .execute("INSERT INTO runtime_identity VALUES (1,?1)", [generation])
            .map_err(unavailable)?;
    } else if version != SCHEMA_VERSION {
        return Err(TaskStoreError::IncompatibleDatabase);
    }
    let stored: String = transaction
        .query_row(
            "SELECT event_generation FROM runtime_identity WHERE id=1",
            [],
            |row| row.get(0),
        )
        .map_err(|_| TaskStoreError::IncompatibleDatabase)?;
    if stored != generation {
        return Err(TaskStoreError::IncompatibleDatabase);
    }
    transaction
        .prepare("SELECT namespace, session_id, turn_id, admission, phase, revision FROM runtime_tasks LIMIT 0")
        .map_err(|_| TaskStoreError::IncompatibleDatabase)?;
    transaction.commit().map_err(unavailable)
}

fn phase_name(phase: TaskPhase) -> &'static str {
    match phase {
        TaskPhase::Admitted => "admitted",
        TaskPhase::Running => "running",
        TaskPhase::CancelRequested => "cancel_requested",
        TaskPhase::Completed => "completed",
        TaskPhase::Failed => "failed",
        TaskPhase::Canceled => "canceled",
        TaskPhase::ReconciliationRequired => "reconciliation_required",
    }
}

fn decode(admission: String, phase: String, revision: i64) -> Result<TaskRecord, TaskStoreError> {
    let admission = serde_json::from_str(&admission).map_err(unavailable)?;
    let phase = match phase.as_str() {
        "admitted" => TaskPhase::Admitted,
        "running" => TaskPhase::Running,
        "cancel_requested" => TaskPhase::CancelRequested,
        "completed" => TaskPhase::Completed,
        "failed" => TaskPhase::Failed,
        "canceled" => TaskPhase::Canceled,
        "reconciliation_required" => TaskPhase::ReconciliationRequired,
        _ => return Err(TaskStoreError::Unavailable),
    };
    Ok(TaskRecord {
        admission,
        phase,
        revision: u64::try_from(revision).map_err(unavailable)?,
    })
}

fn read_record(
    connection: &Connection,
    key: &TaskKey,
) -> Result<Option<TaskRecord>, TaskStoreError> {
    let row = connection
        .query_row(
            "SELECT admission, phase, revision FROM runtime_tasks
             WHERE namespace=?1 AND session_id=?2 AND turn_id=?3",
            params![
                key.namespace,
                key.session_id.to_string(),
                key.turn_id.to_string()
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(unavailable)?;
    let Some((admission, phase, revision)) = row else {
        return Ok(None);
    };
    let record = decode(admission, phase, revision)?;
    if &record.admission.key != key {
        return Err(TaskStoreError::Unavailable);
    }
    Ok(Some(record))
}

#[async_trait]
impl TaskAdmissionStore for SqliteTaskAdmissionStore {
    async fn admit(&self, admission: TaskAdmission) -> Result<AdmissionResult, TaskStoreError> {
        if admission.key.namespace.trim().is_empty() || admission.config_revision.trim().is_empty()
        {
            return Err(TaskStoreError::InvalidAdmission);
        }
        self.run(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(unavailable)?;
            if let Some(existing) = read_record(&transaction, &admission.key)? {
                if existing.admission != admission {
                    return Err(TaskStoreError::Conflict);
                }
                transaction.commit().map_err(unavailable)?;
                return Ok(AdmissionResult::Existing(existing));
            }
            let key = &admission.key;
            transaction
                .execute(
                    "INSERT INTO runtime_tasks
                     (namespace, session_id, turn_id, admission, phase, revision)
                     VALUES (?1,?2,?3,?4,'admitted',0)",
                    params![
                        key.namespace,
                        key.session_id.to_string(),
                        key.turn_id.to_string(),
                        serde_json::to_string(&admission).map_err(unavailable)?
                    ],
                )
                .map_err(unavailable)?;
            transaction.commit().map_err(unavailable)?;
            Ok(AdmissionResult::Created(TaskRecord {
                admission,
                phase: TaskPhase::Admitted,
                revision: 0,
            }))
        })
        .await
    }

    async fn get(&self, key: &TaskKey) -> Result<Option<TaskRecord>, TaskStoreError> {
        let key = key.clone();
        self.run(move |connection| read_record(connection, &key))
            .await
    }

    async fn transition(
        &self,
        key: &TaskKey,
        expected_revision: u64,
        signal: TaskSignal,
    ) -> Result<TaskRecord, TaskStoreError> {
        let key = key.clone();
        self.run(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(unavailable)?;
            let mut record = read_record(&transaction, &key)?.ok_or(TaskStoreError::NotFound)?;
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
                let changed = transaction
                    .execute(
                        "UPDATE runtime_tasks SET phase=?4, revision=?5
                         WHERE namespace=?1 AND session_id=?2 AND turn_id=?3 AND revision=?6",
                        params![
                            key.namespace,
                            key.session_id.to_string(),
                            key.turn_id.to_string(),
                            phase_name(phase),
                            i64::try_from(revision).map_err(unavailable)?,
                            i64::try_from(expected_revision).map_err(unavailable)?
                        ],
                    )
                    .map_err(unavailable)?;
                if changed != 1 {
                    return Err(TaskStoreError::StaleRevision);
                }
                record.phase = phase;
                record.revision = revision;
            }
            transaction.commit().map_err(unavailable)?;
            Ok(record)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TaskFingerprint;
    use tapestry_protocol::{SessionId, TurnId};

    fn admission(namespace: &str) -> TaskAdmission {
        TaskAdmission {
            key: TaskKey {
                namespace: namespace.into(),
                session_id: SessionId::new(),
                turn_id: TurnId::new(),
            },
            fingerprint: TaskFingerprint::from_canonical_bytes(b"request"),
            config_revision: "v1".into(),
        }
    }

    #[tokio::test]
    async fn two_connections_admit_once_and_reopen_preserves_cancel_intent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.db");
        let first = SqliteTaskAdmissionStore::open(&path, "events-a")
            .await
            .unwrap();
        let second = SqliteTaskAdmissionStore::open(&path, "events-a")
            .await
            .unwrap();
        let request = admission("alice");
        let (a, b) = tokio::join!(first.admit(request.clone()), second.admit(request.clone()));
        let outcomes = [a.unwrap(), b.unwrap()];
        assert_eq!(
            outcomes
                .iter()
                .filter(|r| matches!(r, AdmissionResult::Created(_)))
                .count(),
            1
        );
        let mut changed = request.clone();
        changed.config_revision = "v2".into();
        assert_eq!(second.admit(changed).await, Err(TaskStoreError::Conflict));
        first
            .transition(&request.key, 0, TaskSignal::Started)
            .await
            .unwrap();
        let pending = second
            .transition(&request.key, 1, TaskSignal::RequestCancel)
            .await
            .unwrap();
        assert_eq!(pending.phase, TaskPhase::CancelRequested);
        assert_eq!(
            first
                .transition(&request.key, 1, TaskSignal::ConfirmCanceled)
                .await,
            Err(TaskStoreError::StaleRevision)
        );
        drop(first);
        drop(second);
        let reopened = SqliteTaskAdmissionStore::open(&path, "events-a")
            .await
            .unwrap();
        assert_eq!(
            reopened.get(&request.key).await.unwrap(),
            Some(pending.clone())
        );
        assert_eq!(
            reopened.admit(request.clone()).await.unwrap(),
            AdmissionResult::Existing(pending)
        );
        let uncertain = reopened
            .transition(&request.key, 2, TaskSignal::RequireReconciliation)
            .await
            .unwrap();
        assert_eq!(uncertain.phase, TaskPhase::ReconciliationRequired);
        assert!(reopened
            .unfinished("alice", None, 10)
            .await
            .unwrap()
            .is_empty());
        assert!(matches!(
            SqliteTaskAdmissionStore::open(&path, "events-b").await,
            Err(TaskStoreError::IncompatibleDatabase)
        ));
    }

    #[tokio::test]
    async fn unfinished_pages_are_scoped_bounded_and_exclude_terminal_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let store = SqliteTaskAdmissionStore::open(directory.path().join("tasks.db"), "events")
            .await
            .unwrap();
        let mut expected = Vec::new();
        for _ in 0..3 {
            let task = admission("alice");
            expected.push(task.key.clone());
            store.admit(task).await.unwrap();
        }
        expected.sort_by_key(|key| (key.session_id.to_string(), key.turn_id.to_string()));
        let other = admission("bob");
        store.admit(other.clone()).await.unwrap();
        let finished = admission("alice");
        store.admit(finished.clone()).await.unwrap();
        store
            .transition(&finished.key, 0, TaskSignal::ConfirmFailed)
            .await
            .unwrap();
        let mut actual = Vec::new();
        let mut cursor = None;
        loop {
            let page = store.unfinished("alice", cursor.as_ref(), 1).await.unwrap();
            let Some(record) = page.into_iter().next() else {
                break;
            };
            let key = record.admission.key;
            actual.push(key.clone());
            cursor = Some(key);
        }
        assert_eq!(actual, expected);
        assert_eq!(
            store.unfinished("alice", Some(&other.key), 1).await,
            Err(TaskStoreError::InvalidQuery)
        );
        assert_eq!(
            store.unfinished("alice", None, 0).await,
            Err(TaskStoreError::InvalidQuery)
        );
        assert_eq!(
            store.unfinished("alice", None, 201).await,
            Err(TaskStoreError::InvalidQuery)
        );
    }

    #[tokio::test]
    async fn unrelated_database_is_not_migrated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("CREATE TABLE sqlitex(value TEXT); INSERT INTO sqlitex VALUES ('kept');")
            .unwrap();
        drop(connection);
        assert!(matches!(
            SqliteTaskAdmissionStore::open(&path, "events").await,
            Err(TaskStoreError::IncompatibleDatabase)
        ));
        let connection = Connection::open(&path).unwrap();
        let value: String = connection
            .query_row("SELECT value FROM sqlitex", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, "kept");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 0);
    }
}
