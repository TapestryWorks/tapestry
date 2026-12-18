use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::{params, Connection, TransactionBehavior};
use tapestry_protocol::{Event, SessionId};
use tokio::sync::watch;
use tokio::task::spawn_blocking;

use crate::store::store_trait::{
    process_lease, EventStore, EventSubscription, NewEvent, SessionLease, SubscriptionSource,
};
use crate::CoreError;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const SUBSCRIPTION_BATCH_SIZE: i64 = 128;

struct Database {
    connection: Mutex<Connection>,
    changed: watch::Sender<()>,
    lock_dir: Option<PathBuf>,
}

/// A durable event log backed by a SQLite file. Clones share a connection;
/// independently opened handles can also use the same file.
#[derive(Clone)]
pub struct SqliteEventStore {
    database: Arc<Database>,
}

fn store_error(error: impl std::fmt::Display) -> CoreError {
    CoreError::EventStore(error.to_string())
}

#[cfg(unix)]
fn create_private_database_file(path: &Path) -> Result<(), CoreError> {
    use std::fs::OpenOptions;
    use std::io::ErrorKind;
    use std::os::unix::fs::OpenOptionsExt;

    if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
        return Ok(());
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(store_error(error)),
    }
}

impl SqliteEventStore {
    /// Open or create a database file in an existing directory.
    /// On Unix, new database files are accessible only to their owner.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let path = path.as_ref();
        // The bundled SQLite enables URI parsing for names that start with `file:`.
        let path = if path.as_os_str().as_encoded_bytes().starts_with(b"file:") {
            Path::new(".").join(path)
        } else {
            path.to_owned()
        };
        let (connection, lock_dir) = spawn_blocking(move || {
            #[cfg(unix)]
            create_private_database_file(&path)?;
            let connection = Connection::open(&path).map_err(store_error)?;
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(store_error)?;
            connection
                .execute_batch(
                    "PRAGMA synchronous = FULL;
                     CREATE TABLE IF NOT EXISTS tapestry_events (
                         session_id TEXT NOT NULL,
                         log_position INTEGER NOT NULL CHECK (log_position > 0),
                         event_json TEXT NOT NULL,
                         PRIMARY KEY (session_id, log_position)
                     ) WITHOUT ROWID;",
                )
                .map_err(store_error)?;
            let lock_dir = if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
                None
            } else {
                let mut name = path.canonicalize().map_err(store_error)?.into_os_string();
                name.push(".sessions");
                let directory = PathBuf::from(name);
                std::fs::create_dir_all(&directory).map_err(store_error)?;
                Some(directory)
            };
            Ok::<_, CoreError>((connection, lock_dir))
        })
        .await
        .map_err(store_error)??;
        Ok(Self {
            database: Arc::new(Database {
                connection: Mutex::new(connection),
                changed: watch::channel(()).0,
                lock_dir,
            }),
        })
    }

    /// Durable identity used by applications that bind a separate index to this event database.
    pub async fn database_identity(&self) -> Result<String, CoreError> {
        self.run(|connection, _| {
            connection
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS tapestry_store_identity (
                    id INTEGER PRIMARY KEY CHECK(id=1), identity TEXT NOT NULL
                )",
                )
                .map_err(store_error)?;
            connection
                .execute(
                    "INSERT OR IGNORE INTO tapestry_store_identity VALUES (1,?1)",
                    [SessionId::new().to_string()],
                )
                .map_err(store_error)?;
            connection
                .query_row(
                    "SELECT identity FROM tapestry_store_identity WHERE id=1",
                    [],
                    |row| row.get(0),
                )
                .map_err(store_error)
        })
        .await
    }

    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &watch::Sender<()>) -> Result<T, CoreError>
            + Send
            + 'static,
    ) -> Result<T, CoreError> {
        let database = Arc::clone(&self.database);
        spawn_blocking(move || {
            let mut connection = database.connection.lock().map_err(store_error)?;
            operation(&mut connection, &database.changed)
        })
        .await
        .map_err(store_error)?
    }

    async fn read_forward(
        &self,
        session: SessionId,
        after: u64,
        limit: i64,
    ) -> Result<Vec<Event>, CoreError> {
        let Ok(after) = i64::try_from(after) else {
            return Ok(Vec::new());
        };
        self.run(move |connection, _| {
            read_events(
                connection,
                "SELECT event_json FROM tapestry_events
                 WHERE session_id = ?1 AND log_position > ?2
                 ORDER BY log_position ASC LIMIT ?3",
                params![session.to_string(), after, limit],
            )
        })
        .await
    }
}

fn read_events(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<Event>, CoreError> {
    let mut statement = connection.prepare_cached(sql).map_err(store_error)?;
    let mut rows = statement.query(parameters).map_err(store_error)?;
    let mut events = Vec::new();
    while let Some(row) = rows.next().map_err(store_error)? {
        let json = row
            .get_ref(0)
            .map_err(store_error)?
            .as_str()
            .map_err(store_error)?;
        events.push(serde_json::from_str(json).map_err(store_error)?);
    }
    Ok(events)
}

#[async_trait]
impl EventStore for SqliteEventStore {
    async fn acquire_session(&self, session: SessionId) -> Result<SessionLease, CoreError> {
        let Some(directory) = &self.database.lock_dir else {
            return process_lease(session);
        };
        let path = directory.join(session.to_string());
        spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .map_err(store_error)?;
            match file.try_lock() {
                Ok(()) => Ok(SessionLease::new(file)),
                Err(std::fs::TryLockError::WouldBlock) => Err(CoreError::TurnInProgress),
                Err(std::fs::TryLockError::Error(error)) => Err(store_error(error)),
            }
        })
        .await
        .map_err(store_error)?
    }

    async fn append(&self, session: SessionId, event: NewEvent) -> Result<Event, CoreError> {
        self.append_leased(session, event, None).await
    }

    async fn append_leased(
        &self,
        session: SessionId,
        event: NewEvent,
        lease: Option<SessionLease>,
    ) -> Result<Event, CoreError> {
        self.run(move |connection, changed| {
            let _lease = lease;
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(store_error)?;
            let session_id = session.to_string();
            let previous: i64 = transaction
                .query_row(
                    "SELECT COALESCE(MAX(log_position), 0) FROM tapestry_events WHERE session_id = ?1",
                    [&session_id],
                    |row| row.get(0),
                )
                .map_err(store_error)?;
            let position = previous
                .checked_add(1)
                .ok_or_else(|| store_error("log position overflow"))?;
            let event = Event {
                id: event.id,
                log_position: position as u64,
                session_id: session,
                turn_id: event.turn_id,
                timestamp_ms: event.timestamp_ms,
                msg: event.msg,
            };
            let json = serde_json::to_string(&event).map_err(store_error)?;
            // Reject payloads that serialization accepts but replay cannot decode.
            serde_json::from_str::<Event>(&json).map_err(store_error)?;
            transaction
                .execute(
                    "INSERT INTO tapestry_events (session_id, log_position, event_json)
                     VALUES (?1, ?2, ?3)",
                    params![session_id, position, json],
                )
                .map_err(store_error)?;
            transaction.commit().map_err(store_error)?;
            changed.send_replace(());
            Ok(event)
        })
        .await
    }

    async fn read_after(&self, session: SessionId, after: u64) -> Result<Vec<Event>, CoreError> {
        self.read_forward(session, after, -1).await
    }

    async fn read_before(
        &self,
        session: SessionId,
        before: u64,
        limit: usize,
    ) -> Result<Vec<Event>, CoreError> {
        let last = i64::try_from(before.saturating_sub(1)).unwrap_or(i64::MAX);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.run(move |connection, _| {
            read_events(
                connection,
                "SELECT event_json FROM tapestry_events
                 WHERE session_id = ?1 AND log_position <= ?2
                 ORDER BY log_position DESC LIMIT ?3",
                params![session.to_string(), last, limit],
            )
        })
        .await
    }

    async fn subscribe(
        &self,
        session: SessionId,
        after: u64,
    ) -> Result<EventSubscription, CoreError> {
        Ok(EventSubscription::new(SqliteSubscription {
            database: Arc::downgrade(&self.database),
            changed: self.database.changed.subscribe(),
            session,
            cursor: after,
            buffer: VecDeque::new(),
        }))
    }
}

struct SqliteSubscription {
    database: Weak<Database>,
    changed: watch::Receiver<()>,
    session: SessionId,
    cursor: u64,
    buffer: VecDeque<Event>,
}

#[async_trait]
impl SubscriptionSource for SqliteSubscription {
    async fn next(&mut self) -> Option<Result<Event, CoreError>> {
        loop {
            if let Some(event) = self.buffer.pop_front() {
                self.cursor = event.log_position;
                return Some(Ok(event));
            }

            self.changed.borrow_and_update();
            let store = SqliteEventStore {
                database: self.database.upgrade()?,
            };
            let events = store
                .read_forward(self.session, self.cursor, SUBSCRIPTION_BATCH_SIZE)
                .await;
            drop(store);
            match events {
                Ok(events) if !events.is_empty() => self.buffer = events.into(),
                Ok(_) => {
                    // Local appends wake immediately. Other connections are detected by polling.
                    tokio::select! {
                        changed = self.changed.changed() => {
                            if changed.is_err() {
                                return None;
                            }
                        }
                        () = tokio::time::sleep(POLL_INTERVAL) => {}
                    }
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tapestry_protocol::{
        EventMsg, SubmissionId, ToolCallBeginEvent, ToolCallId, TurnId, UserMessageEvent,
    };

    use super::*;

    fn new_event(content: &str) -> NewEvent {
        NewEvent {
            id: SubmissionId::new(),
            turn_id: Some(TurnId::new()),
            timestamp_ms: 123,
            msg: EventMsg::UserMessage(UserMessageEvent {
                name: Some("Alice".into()),
                content: content.into(),
            }),
        }
    }

    #[tokio::test]
    async fn independent_connections_share_execution_lease() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.sqlite");
        let left = SqliteEventStore::open(&path).await.unwrap();
        let right = SqliteEventStore::open(&path).await.unwrap();
        let session = SessionId::new();
        let lease = left.acquire_session(session).await.unwrap();
        let pending_write = lease.clone();
        assert!(matches!(
            right.acquire_session(session).await,
            Err(CoreError::TurnInProgress)
        ));
        let other = right.acquire_session(SessionId::new()).await.unwrap();
        drop(other);
        drop(lease);
        assert!(matches!(
            right.acquire_session(session).await,
            Err(CoreError::TurnInProgress)
        ));
        drop(pending_write);
        assert!(right.acquire_session(session).await.is_ok());
    }

    #[tokio::test]
    async fn reopens_disk_log_and_preserves_positions_and_session_isolation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.sqlite");
        let session = SessionId::new();
        let other = SessionId::new();
        let store = SqliteEventStore::open(&path).await.unwrap();
        let first = store.append(session, new_event("first")).await.unwrap();
        assert_eq!(first.log_position, 1);
        assert_eq!(
            store
                .append(other, new_event("other"))
                .await
                .unwrap()
                .log_position,
            1
        );
        drop(store);

        let store = SqliteEventStore::open(&path).await.unwrap();
        assert_eq!(
            store.read_after(session, 0).await.unwrap(),
            std::slice::from_ref(&first)
        );
        let second = store.append(session, new_event("second")).await.unwrap();
        assert_eq!(second.log_position, 2);
        assert_eq!(
            store.read_after(session, 1).await.unwrap(),
            std::slice::from_ref(&second)
        );
        assert_eq!(store.read_before(session, 2, 5).await.unwrap(), [first]);
        assert_eq!(
            store.read_before(session, u64::MAX, 1).await.unwrap(),
            [second]
        );
        assert!(store.read_before(session, 0, 5).await.unwrap().is_empty());
        assert!(store
            .read_after(session, u64::MAX)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn rejects_unreplayable_events_without_advancing_the_disk_log() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.sqlite");
        let store = SqliteEventStore::open(&path).await.unwrap();
        let session = SessionId::new();
        let first = store.append(session, new_event("first")).await.unwrap();

        let arguments = format!("{}0{}", "[".repeat(126), "]".repeat(126));
        let mut invalid = new_event("unused");
        invalid.msg = EventMsg::ToolCallBegin(ToolCallBeginEvent {
            tool_call_id: ToolCallId::from("nested"),
            tool_name: "echo".into(),
            arguments: serde_json::from_str(&arguments).unwrap(),
        });
        let error = store.append(session, invalid).await.unwrap_err();
        assert!(
            matches!(error, CoreError::EventStore(message) if message.contains("recursion limit exceeded"))
        );

        let second = store.append(session, new_event("second")).await.unwrap();
        assert_eq!(second.log_position, first.log_position + 1);
        drop(store);
        let store = SqliteEventStore::open(&path).await.unwrap();
        assert_eq!(store.read_after(session, 0).await.unwrap(), [first, second]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_database_is_private_and_reopening_preserves_existing_permissions() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.sqlite");
        let store = SqliteEventStore::open(&path).await.unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
        drop(store);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let _store = SqliteEventStore::open(&path).await.unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn treats_uri_like_filenames_as_literal_paths() {
        let directory = tempfile::Builder::new()
            .prefix("file:")
            .tempdir_in(".")
            .unwrap();
        let path =
            Path::new(directory.path().file_name().unwrap()).join("events.sqlite?mode=memory");
        let session = SessionId::new();
        let store = SqliteEventStore::open(&path).await.unwrap();
        let first = store.append(session, new_event("first")).await.unwrap();
        drop(store);
        let store = SqliteEventStore::open(&path).await.unwrap();
        assert_eq!(store.read_after(session, 0).await.unwrap(), [first]);
    }

    #[tokio::test]
    async fn concurrent_connections_allocate_contiguous_positions_and_subscriptions_follow() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.sqlite");
        let store = SqliteEventStore::open(&path).await.unwrap();
        let other = SqliteEventStore::open(&path).await.unwrap();
        let session = SessionId::new();
        let mut subscription = store.subscribe(session, 0).await.unwrap();
        let (left, right) = tokio::join!(
            store.append(session, new_event("left")),
            other.append(session, new_event("right"))
        );
        let mut expected = vec![left.unwrap(), right.unwrap()];
        expected.sort_by_key(|event| event.log_position);
        for (index, event) in expected.into_iter().enumerate() {
            assert_eq!(event.log_position, index as u64 + 1);
            assert_eq!(subscription.next().await.unwrap().unwrap(), event);
        }

        let (appended, received) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                other.append(session, new_event("later")).await.unwrap()
            },
            tokio::time::timeout(Duration::from_secs(2), subscription.next())
        );
        assert_eq!(received.unwrap().unwrap().unwrap(), appended);
        drop(store);
        assert!(subscription.next().await.is_none());
    }
}
