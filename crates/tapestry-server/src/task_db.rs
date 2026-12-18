//! Durable admission and projection cache for the A2A server.
use std::{fs::OpenOptions, path::Path, sync::Mutex};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tapestry_protocol::{SessionId, SessionSettings, TurnId};

use crate::tasks::TaskSnapshot;

pub(crate) struct TaskDb {
    db: Mutex<Connection>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Admission {
    pub id: TurnId,
    pub session: SessionId,
    pub owner: Option<String>,
    pub content: String,
    pub settings: SessionSettings,
}

impl TaskDb {
    pub fn open(path: &Path, events: &Path, event_identity: &str, agent: &str) -> Result<Self> {
        if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
            anyhow::bail!("A2A task database must be a persistent file");
        }
        // File precreation must not open an existing database descriptor:
        // on Unix closing that descriptor can release this process's SQLite locks.
        static OPEN: Mutex<()> = Mutex::new(());
        let _opening = OPEN.lock().unwrap();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let canonical = path.canonicalize()?;
        anyhow::ensure!(
            canonical != events,
            "event and task databases must be separate files"
        );
        let original = std::fs::metadata(&canonical)?;
        anyhow::ensure!(original.is_file(), "task database must be a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            anyhow::ensure!(
                original.nlink() == 1,
                "task database must not be hard linked"
            );
        }
        // SQLite acquires an exclusive lock on the database itself, not on a
        // path-derived sidecar; the task store uses this one connection only.
        let db = Connection::open(&canonical)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        let journal: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        anyhow::ensure!(
            journal == "delete",
            "task database requires DELETE journal mode"
        );
        db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .context("A2A task database already has an owner or cannot be locked")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let current = std::fs::metadata(&canonical)?;
            anyhow::ensure!(
                current.nlink() == 1
                    && original.dev() == current.dev()
                    && original.ino() == current.ino(),
                "task database changed during setup"
            );
        }
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS a2a_tasks (
            id TEXT PRIMARY KEY, admission TEXT NOT NULL, snapshot TEXT NOT NULL,
            sequence INTEGER NOT NULL, cursor INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS a2a_runtime_identity (
                id INTEGER PRIMARY KEY CHECK(id=1), agent TEXT NOT NULL, event_path BLOB NOT NULL, event_identity TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS a2a_witness (session TEXT PRIMARY KEY, cursor INTEGER NOT NULL, digest BLOB NOT NULL)",
        )?;
        let event_path = events.as_os_str().as_encoded_bytes();
        db.execute(
            "INSERT OR IGNORE INTO a2a_runtime_identity VALUES (1,?1,?2,?3)",
            params![agent, event_path, event_identity],
        )?;
        let compatible: bool = db.query_row(
            "SELECT agent=?1 AND event_path=?2 AND event_identity=?3 FROM a2a_runtime_identity WHERE id=1",
            params![agent, event_path, event_identity],
            |r| r.get(0),
        )?;
        anyhow::ensure!(
            compatible,
            "task DB belongs to a different agent or event store"
        );
        Ok(Self { db: Mutex::new(db) })
    }

    pub fn admit(&self, task: &Admission, snapshot: &TaskSnapshot, seq: u64) -> Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO a2a_tasks(id, admission, snapshot, sequence) VALUES (?1,?2,?3,?4)",
            params![
                task.id.to_string(),
                serde_json::to_string(task)?,
                serde_json::to_string(snapshot)?,
                i64::try_from(seq)?
            ],
        )?;
        Ok(())
    }

    pub fn save(&self, id: &str, snapshot: &TaskSnapshot, seq: u64, cursor: u64) -> Result<()> {
        let changed = self.db.lock().unwrap().execute(
            "UPDATE a2a_tasks SET snapshot=?2, sequence=?3, cursor=?4 WHERE id=?1",
            params![
                id,
                serde_json::to_string(snapshot)?,
                i64::try_from(seq)?,
                i64::try_from(cursor)?
            ],
        )?;
        anyhow::ensure!(changed == 1, "A2A task admission disappeared");
        Ok(())
    }

    pub fn witness(
        &self,
        session: SessionId,
        events: &[tapestry_protocol::Event],
        snapshot_cursor: u64,
    ) -> Result<()> {
        fn digest(events: &[tapestry_protocol::Event]) -> Result<[u8; 32]> {
            events
                .iter()
                .enumerate()
                .try_fold([0u8; 32], |prev, (idx, event)| {
                    anyhow::ensure!(
                        event.log_position == idx as u64 + 1,
                        "event positions are not contiguous"
                    );
                    hash(prev, event)
                })
        }
        let head = self.head(session)?;
        anyhow::ensure!(
            head.0 >= snapshot_cursor && head.0 == events.len() as u64 && digest(events)? == head.1,
            "event log does not match the durable witness"
        );
        Ok(())
    }

    fn head(&self, session: SessionId) -> Result<(u64, [u8; 32])> {
        use rusqlite::OptionalExtension;
        let row = self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT cursor,digest FROM a2a_witness WHERE session=?1",
                [session.to_string()],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        match row {
            Some((pos, digest)) => Ok((
                u64::try_from(pos)?,
                digest
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid event digest"))?,
            )),
            None => Ok((0, [0; 32])),
        }
    }

    pub fn witness_append(&self, event: &tapestry_protocol::Event) -> Result<()> {
        let (pos, prev) = self.head(event.session_id)?;
        anyhow::ensure!(
            pos.checked_add(1) == Some(event.log_position),
            "event witness cursor conflict"
        );
        self.db.lock().unwrap().execute(
            "INSERT INTO a2a_witness VALUES (?1,?2,?3)
             ON CONFLICT(session) DO UPDATE SET cursor=excluded.cursor,digest=excluded.digest",
            params![
                event.session_id.to_string(),
                i64::try_from(event.log_position)?,
                hash(prev, event)?.as_slice()
            ],
        )?;
        Ok(())
    }

    pub fn load(&self) -> Result<Vec<(Admission, TaskSnapshot, u64, u64)>> {
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare("SELECT id,admission,snapshot,sequence,cursor FROM a2a_tasks")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut sequences = std::collections::HashSet::new();
        rows.map(|r| {
            let (id, a, s, seq, cursor) = r?;
            let task: Admission = serde_json::from_str(&a)?;
            let snapshot: TaskSnapshot = serde_json::from_str(&s)?;
            anyhow::ensure!(
                task.id.to_string() == id
                    && snapshot.task.id == id
                    && snapshot.task.context_id == task.session.to_string()
                    && sequences.insert(seq),
                "contradictory durable task identity or sequence"
            );
            Ok((task, snapshot, u64::try_from(seq)?, u64::try_from(cursor)?))
        })
        .collect()
    }
}

fn hash(previous: [u8; 32], event: &tapestry_protocol::Event) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    digest.update(previous);
    digest.update(serde_json::to_vec(event)?);
    Ok(digest.finalize().into())
}

/// Write the cross-database witness before core can act on a recorded event.
pub(crate) struct WitnessedStore {
    pub inner: tapestry_core::NamespacedEventStore,
    pub db: std::sync::Arc<TaskDb>,
}

#[async_trait::async_trait]
impl tapestry_core::EventStore for WitnessedStore {
    async fn acquire_session(
        &self,
        s: SessionId,
    ) -> Result<tapestry_core::SessionLease, tapestry_core::CoreError> {
        self.inner.acquire_session(s).await
    }

    async fn append(
        &self,
        s: SessionId,
        e: tapestry_core::NewEvent,
    ) -> Result<tapestry_protocol::Event, tapestry_core::CoreError> {
        self.append_leased(s, e, None).await
    }

    async fn append_leased(
        &self,
        s: SessionId,
        e: tapestry_core::NewEvent,
        lease: Option<tapestry_core::SessionLease>,
    ) -> Result<tapestry_protocol::Event, tapestry_core::CoreError> {
        let event = self.inner.append_leased(s, e, lease.clone()).await?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            db.witness_append(&event)
                .map_err(|error| tapestry_core::CoreError::EventStore(error.to_string()))?;
            Ok(event)
        })
        .await
        .map_err(|error| tapestry_core::CoreError::EventStore(error.to_string()))?
    }

    async fn read_after(
        &self,
        s: SessionId,
        cursor: u64,
    ) -> Result<Vec<tapestry_protocol::Event>, tapestry_core::CoreError> {
        let events = self.inner.read_after(s, cursor).await?;
        if cursor == 0 {
            self.db
                .witness(s, &events, 0)
                .map_err(|error| tapestry_core::CoreError::EventStore(error.to_string()))?;
        }
        Ok(events)
    }

    async fn read_before(
        &self,
        s: SessionId,
        cursor: u64,
        limit: usize,
    ) -> Result<Vec<tapestry_protocol::Event>, tapestry_core::CoreError> {
        self.inner.read_before(s, cursor, limit).await
    }

    async fn subscribe(
        &self,
        s: SessionId,
        cursor: u64,
    ) -> Result<tapestry_core::EventSubscription, tapestry_core::CoreError> {
        Ok(tapestry_core::EventSubscription::new(
            WitnessedSubscription {
                inner: self.inner.subscribe(s, cursor).await?,
                db: self.db.clone(),
                pending: None,
            },
        ))
    }
}

struct WitnessedSubscription {
    inner: tapestry_core::EventSubscription,
    db: std::sync::Arc<TaskDb>,
    pending: Option<tapestry_protocol::Event>,
}

#[async_trait::async_trait]
impl tapestry_core::SubscriptionSource for WitnessedSubscription {
    async fn next(&mut self) -> Option<Result<tapestry_protocol::Event, tapestry_core::CoreError>> {
        if self.pending.is_none() {
            match self.inner.next().await? {
                Ok(event) => self.pending = Some(event),
                Err(error) => return Some(Err(error)),
            }
        }

        // The underlying subscription has advanced its cursor. Keep the frame
        // on self while waiting so a competing completion signal can drop this
        // future without skipping the frame during the subsequent drain.
        let event = self.pending.as_ref().expect("pending event");
        let (session, position) = (event.session_id, event.log_position);
        loop {
            match self.db.head(session) {
                Ok((head, _)) if head >= position => return self.pending.take().map(Ok),
                Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                Err(error) => {
                    // Do not clear the pending frame and advance past a failed witness.
                    return Some(Err(tapestry_core::CoreError::EventStore(error.to_string())));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn completion_cannot_discard_terminal_frame_waiting_for_its_witness() {
        use tapestry_core::{EventStore, InMemoryEventStore, NewEvent, SubscriptionSource};
        use tapestry_protocol::{EventMsg, SubmissionId, TurnCompleteEvent};

        let dir = tempfile::tempdir().unwrap();
        let db = TaskDb::open(
            &dir.path().join("tasks"),
            &dir.path().join("events"),
            "generation",
            "agent",
        )
        .unwrap();
        let inner = InMemoryEventStore::default();
        let session = SessionId::new();
        let event = inner
            .append(
                session,
                NewEvent {
                    id: SubmissionId::new(),
                    turn_id: Some(TurnId::new()),
                    timestamp_ms: 0,
                    msg: EventMsg::TurnComplete(TurnCompleteEvent {
                        last_agent_message: Some("done".into()),
                        finish_reason: Default::default(),
                    }),
                },
            )
            .await
            .unwrap();
        let mut reader = WitnessedSubscription {
            inner: inner.subscribe(session, 0).await.unwrap(),
            db: std::sync::Arc::new(db),
            pending: None,
        };

        // next() is polled first: the in-memory source returns the terminal
        // frame synchronously, but the missing witness keeps next() pending.
        // Completion wins that same poll and drops the read, like Turn::events.
        tokio::select! {
            biased;
            result = reader.next() => panic!("published an unwitnessed event: {result:?}"),
            () = std::future::ready(()) => {}
        }
        reader.db.witness_append(&event).unwrap();
        {
            let read = reader.next();
            tokio::pin!(read);
            match futures_util::poll!(&mut read) {
                std::task::Poll::Ready(Some(Ok(retained))) => assert_eq!(retained, event),
                other => panic!("terminal drain lost the frame: {other:?}"),
            }
        }
        let read = reader.next();
        tokio::pin!(read);
        assert!(
            futures_util::poll!(&mut read).is_pending(),
            "duplicate frame"
        );
    }

    #[test]
    fn task_database_exclusive_owner_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks");
        let events = dir.path().join("events");
        let owner = TaskDb::open(&path, &events, "generation-a", "agent").unwrap();
        assert!(TaskDb::open(&path, &events, "generation-a", "agent").is_err());
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias");
            std::fs::hard_link(&path, &alias).unwrap();
            assert!(TaskDb::open(&alias, &events, "generation-a", "agent").is_err());
            std::fs::remove_file(alias).unwrap();
            assert!(TaskDb::open(&path, &events, "generation-a", "agent").is_err());
        }
        drop(owner);
        assert!(TaskDb::open(&path, &events, "generation-b", "agent").is_err());
        assert!(TaskDb::open(&path, &events, "generation-a", "agent").is_ok());
    }
}
