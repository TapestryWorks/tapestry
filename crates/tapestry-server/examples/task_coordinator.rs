//! Run an offline engine turn once through the single-owner coordinator.

use std::{sync::Arc, time::Duration};

use tapestry_core::{AgentEngine, MockLlm, SqliteEventStore};
use tapestry_protocol::{SessionId, SessionSettings, TurnId};
use tapestry_server::{
    CoordinatedTaskRequest, SqliteTaskAdmissionStore, TaskCoordinator, TaskKey, TaskPhase,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let events = Arc::new(SqliteEventStore::open(directory.path().join("events.db")).await?);
    let store = Arc::new(
        SqliteTaskAdmissionStore::open(
            directory.path().join("tasks.db"),
            events.database_identity().await?,
        )
        .await?,
    );
    let engine = AgentEngine::builder(Arc::new(MockLlm)).build().await?;
    let coordinator = TaskCoordinator::new(engine, store, events);
    let key = TaskKey {
        namespace: "demo/verified-principal".into(),
        session_id: SessionId::new(),
        turn_id: TurnId::new(),
    };
    let request = || CoordinatedTaskRequest {
        key: key.clone(),
        content: "Hello from the coordinator".into(),
        name: None,
        profile: None,
        settings: SessionSettings::default(),
        config_revision: "demo-v1".into(),
    };
    coordinator.start(request()).await?;
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = coordinator.status(&key).await?.expect("admitted task");
            if record.phase.is_terminal() {
                return Ok::<_, tapestry_server::TaskStoreError>(record);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(outcome.phase, TaskPhase::Completed);
    assert_eq!(coordinator.start(request()).await?, outcome);
    println!(
        "completed once; identical retry observes {:?}",
        outcome.phase
    );
    Ok(())
}
