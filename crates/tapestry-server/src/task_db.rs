//! Durable admission and projection cache for the A2A server.
use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::Mutex,
};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use tapestry_protocol::{SessionId, SessionSettings, TurnId};

use crate::tasks::TaskSnapshot;

pub(crate) struct TaskDb {
    db: Mutex<Connection>,
    _lease: File,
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
    pub fn open(path: &Path, events: &Path, agent: &str) -> Result<Self> {
        if path.as_os_str().is_empty() || path.as_os_str() == ":memory:" {
            anyhow::bail!("A2A task database must be a persistent file");
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        // A separate lock inode keeps SQLite's own locking independent. Derive
        // its path from the canonical DB path so aliases cannot bypass it.
        let canonical = path.canonicalize()?;
        anyhow::ensure!(
            canonical != events,
            "event and task databases must be separate files"
        );
        let mut lock = canonical.clone().into_os_string();
        lock.push(".a2a.lock");
        let lease = options.open(lock)?;
        lease
            .try_lock()
            .context("A2A task database already has an owner")?;
        drop(file);
        let db = Connection::open(canonical)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS a2a_tasks (
            id TEXT PRIMARY KEY, admission TEXT NOT NULL, snapshot TEXT NOT NULL,
            sequence INTEGER NOT NULL, cursor INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS a2a_runtime_identity (
                id INTEGER PRIMARY KEY CHECK(id=1), agent TEXT NOT NULL, event_path BLOB NOT NULL
            )",
        )?;
        let event_path = events.as_os_str().as_encoded_bytes();
        db.execute(
            "INSERT OR IGNORE INTO a2a_runtime_identity VALUES (1,?1,?2)",
            params![agent, event_path],
        )?;
        let compatible: bool = db.query_row(
            "SELECT agent=?1 AND event_path=?2 FROM a2a_runtime_identity WHERE id=1",
            params![agent, event_path],
            |r| r.get(0),
        )?;
        anyhow::ensure!(
            compatible,
            "task DB belongs to a different agent or event store"
        );
        Ok(Self {
            db: Mutex::new(db),
            _lease: lease,
        })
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

    pub fn load(&self) -> Result<Vec<(Admission, TaskSnapshot, u64, u64)>> {
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare("SELECT admission,snapshot,sequence,cursor FROM a2a_tasks")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        rows.map(|r| {
            let (a, s, seq, cursor) = r?;
            Ok((
                serde_json::from_str(&a)?,
                serde_json::from_str(&s)?,
                u64::try_from(seq)?,
                u64::try_from(cursor)?,
            ))
        })
        .collect()
    }
}
