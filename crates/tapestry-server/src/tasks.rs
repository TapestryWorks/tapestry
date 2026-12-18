use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use crate::task_db::{Admission, TaskDb};
use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{stream, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tapestry_adapter_a2a::{
    A2aAdapter, Artifact, StreamResponse, Task, TaskArtifactUpdateEvent, TaskState, TaskStatus,
    TaskStatusUpdateEvent,
};
use tapestry_protocol::{EventAdapter, TurnId};
use tokio::{
    sync::{broadcast, watch},
    task::AbortHandle,
};

use crate::{turn::Turn, A2aTaskPrincipal, ApiError};

const MAX_TASKS: usize = 256;
const BUFFERED_UPDATES: usize = 64;

#[derive(Default)]
pub(crate) struct TaskStore {
    tasks: Mutex<HashMap<TurnId, Arc<TrackedTask>>>,
    updates: Arc<AtomicU64>,
    pub(crate) db: Option<Arc<TaskDb>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct TaskSnapshot {
    #[serde(flatten)]
    pub task: Task,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifacts: Option<Vec<Artifact>>,
}

pub(crate) struct TrackedTask {
    owner: Option<A2aTaskPrincipal>,
    abort: Mutex<Option<AbortHandle>>,
    pub(crate) lifecycle: tokio::sync::Mutex<()>,
    db: Option<Arc<TaskDb>>,
    state: Mutex<TaskStateData>,
    completed: watch::Sender<bool>,
    updates: broadcast::Sender<StreamResponse>,
    sequence: Arc<AtomicU64>,
}

struct TaskStateData {
    snapshot: TaskSnapshot,
    updated_at: u64,
    cursor: u64,
    status_time: DateTime<Utc>,
    finished_artifacts: HashSet<String>,
}

impl TaskSnapshot {
    fn terminal(&self) -> bool {
        self.task.status.state != TaskState::Working
    }
}

pub(crate) struct TaskListOptions<'a> {
    pub owner: Option<&'a A2aTaskPrincipal>,
    pub before: u64,
    pub context_id: Option<&'a str>,
    pub status: Option<TaskState>,
    pub status_since: Option<DateTime<Utc>>,
    pub limit: usize,
    pub include_artifacts: bool,
}

impl TaskStore {
    pub fn durable(db: TaskDb) -> Self {
        Self {
            db: Some(Arc::new(db)),
            ..Self::default()
        }
    }

    pub fn restore(
        &self,
        admission: &Admission,
        snapshot: TaskSnapshot,
        seq: u64,
        cursor: u64,
    ) -> Arc<TrackedTask> {
        self.updates
            .fetch_max(seq.saturating_add(1), Ordering::Relaxed);
        let task = self.track(admission, snapshot, seq, cursor);
        self.tasks
            .lock()
            .unwrap()
            .insert(admission.id, task.clone());
        task
    }

    fn track(
        &self,
        admission: &Admission,
        snapshot: TaskSnapshot,
        seq: u64,
        cursor: u64,
    ) -> Arc<TrackedTask> {
        let terminal = snapshot.terminal();
        let status_time = snapshot
            .task
            .status
            .timestamp
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        Arc::new(TrackedTask {
            owner: admission.owner.clone().map(A2aTaskPrincipal),
            abort: Mutex::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
            db: self.db.clone(),
            state: Mutex::new(TaskStateData {
                snapshot,
                updated_at: seq,
                cursor,
                status_time,
                finished_artifacts: HashSet::new(),
            }),
            completed: watch::channel(terminal).0,
            updates: broadcast::channel(BUFFERED_UPDATES).0,
            sequence: self.updates.clone(),
        })
    }

    pub fn insert(&self, admission: &Admission) -> Result<Arc<TrackedTask>, ApiError> {
        let mut tasks = self.tasks.lock().expect("task store mutex poisoned");
        let too_many = || ApiError {
            status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
            message: "too many active tasks".into(),
        };
        if self.db.is_none() && tasks.len() >= MAX_TASKS {
            let oldest = tasks
                .iter()
                .filter_map(|(id, task)| {
                    let state = task.state.lock().unwrap();
                    state.snapshot.terminal().then_some((*id, state.updated_at))
                })
                .min_by_key(|(_, updated_at)| *updated_at)
                .ok_or_else(too_many)?
                .0;
            tasks.remove(&oldest);
        } else if self.db.is_some()
            && tasks
                .values()
                .filter(|task| !task.snapshot().terminal())
                .count()
                >= MAX_TASKS
        {
            return Err(too_many());
        }
        let now = Utc::now();
        let snapshot = TaskSnapshot {
            task: Task {
                id: admission.id.to_string(),
                context_id: admission.session.to_string(),
                status: status(TaskState::Working, now),
            },
            artifacts: Some(Vec::new()),
        };
        let seq = self.updates.fetch_add(1, Ordering::Relaxed);
        if let Some(db) = &self.db {
            db.admit(admission, &snapshot, seq).map_err(|error| {
                tracing::error!(%error, "persist task admission");
                ApiError::internal()
            })?;
        }
        let task = self.track(admission, snapshot, seq, 0);
        tasks.insert(admission.id, task.clone());
        Ok(task)
    }

    pub fn get(&self, id: TurnId, owner: Option<&A2aTaskPrincipal>) -> Option<Arc<TrackedTask>> {
        self.tasks
            .lock()
            .expect("task store mutex poisoned")
            .get(&id)
            .filter(|task| task.owner.as_ref() == owner)
            .cloned()
    }

    pub fn list(&self, options: TaskListOptions<'_>) -> (Vec<TaskSnapshot>, Option<u64>, usize) {
        let TaskListOptions {
            owner,
            before,
            context_id,
            status,
            status_since,
            limit,
            include_artifacts,
        } = options;
        // Anonymous callers can retrieve a task using its unguessable ID.
        // Only verified principals can enumerate their tasks.
        let Some(owner) = owner else {
            return (Vec::new(), None, 0);
        };
        let tasks = self.tasks.lock().expect("task store mutex poisoned");
        let matching = tasks
            .values()
            .filter(|task| task.owner.as_ref() == Some(owner))
            .filter_map(|task| {
                let state = task.state.lock().expect("task mutex poisoned");
                let current = &state.snapshot.task;
                (context_id.is_none_or(|id| current.context_id == id)
                    && status.is_none_or(|status| current.status.state == status)
                    && status_since.is_none_or(|since| state.status_time >= since))
                .then(|| {
                    let snapshot = TaskSnapshot {
                        task: current.clone(),
                        artifacts: include_artifacts
                            .then(|| state.snapshot.artifacts.clone().unwrap_or_default()),
                    };
                    (state.updated_at, snapshot)
                })
            });
        let mut total = 0;
        let mut available: Vec<_> = matching
            .filter(|(sequence, _)| {
                total += 1;
                *sequence < before
            })
            .collect();
        available.sort_unstable_by_key(|(sequence, _)| std::cmp::Reverse(*sequence));
        let next = (available.len() > limit).then(|| available[limit - 1].0);
        let page = available
            .into_iter()
            .take(limit)
            .map(|(_, task)| task)
            .collect();
        (page, next, total)
    }
}

impl TrackedTask {
    pub fn is_durable(&self) -> bool {
        self.db.is_some()
    }

    pub fn snapshot(&self) -> TaskSnapshot {
        self.state
            .lock()
            .expect("task mutex poisoned")
            .snapshot
            .clone()
    }

    pub async fn wait(&self) -> TaskSnapshot {
        let mut completion = self.completed.subscribe();
        let _ = completion.wait_for(|completed| *completed).await;
        self.snapshot()
    }

    pub fn cancel(&self) -> Result<Option<TaskSnapshot>, ApiError> {
        let mut state = self.state.lock().expect("task mutex poisoned");
        match state.snapshot.task.status.state {
            TaskState::Working => {
                let now = Utc::now();
                let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
                let mut snapshot = state.snapshot.clone();
                snapshot.task.status = status(TaskState::Canceled, now);
                // Persist cancellation before acknowledging or aborting. A
                // restart between these operations must never revive the task.
                if let Some(db) = &self.db {
                    db.save(&snapshot.task.id, &snapshot, seq, state.cursor)
                        .map_err(|error| {
                            tracing::error!(%error, "persist A2A cancellation");
                            ApiError::internal()
                        })?;
                }
                if let Some(abort) = self.abort.lock().unwrap().as_ref() {
                    abort.abort();
                }
                state.snapshot = snapshot;
                state.status_time = now;
                state.updated_at = seq;
                let _ = self.updates.send(status_update(&state.snapshot.task));
                self.completed.send_replace(true);
            }
            TaskState::Canceled => {}
            _ => return Ok(None),
        }
        Ok(Some(state.snapshot.clone()))
    }

    pub fn set_abort(&self, abort: AbortHandle) {
        let state = self.state.lock().unwrap();
        if state.snapshot.terminal() {
            abort.abort();
        }
        *self.abort.lock().unwrap() = Some(abort);
    }

    pub fn fail_restart(&self, message: &str) {
        use tapestry_adapter_a2a::{Message, Part, Role};
        let mut state = self.state.lock().unwrap();
        if state.snapshot.terminal() {
            return;
        }
        let mut next = status(TaskState::Failed, Utc::now());
        next.message = Some(Message {
            message_id: format!("{}:restart", state.snapshot.task.id),
            task_id: state.snapshot.task.id.clone(),
            context_id: state.snapshot.task.context_id.clone(),
            role: Role::Agent,
            parts: vec![Part {
                text: message.into(),
            }],
        });
        self.finish(&mut state, next);
    }

    pub fn cursor(&self) -> u64 {
        self.state.lock().unwrap().cursor
    }

    pub fn replay(&self, events: &[tapestry_protocol::Event]) -> A2aAdapter {
        let mut adapter = A2aAdapter::new();
        let persisted = self.cursor();
        for event in events {
            for frame in adapter.adapt(event) {
                if event.log_position > persisted {
                    self.record(frame, event.log_position);
                } else if let StreamResponse::ArtifactUpdate(update) = frame {
                    if update.last_chunk {
                        self.state
                            .lock()
                            .unwrap()
                            .finished_artifacts
                            .insert(update.artifact.artifact_id);
                    }
                }
            }
        }
        adapter
    }

    pub async fn run(self: Arc<Self>, turn: Turn, mut adapter: A2aAdapter) {
        let mut events = Box::pin(turn.events());
        let mut completion = self.completed.subscribe();
        loop {
            let event = tokio::select! {
                biased;
                _ = completion.wait_for(|done| *done) => return,
                event = events.next() => event,
            };
            let Some(Ok(event)) = event else {
                break;
            };
            for update in adapter.adapt(&event) {
                self.record(update, event.log_position);
            }
        }
        let mut state = self.state.lock().expect("task mutex poisoned");
        if !state.snapshot.terminal() {
            self.finish(&mut state, status(TaskState::Failed, Utc::now()));
        }
    }

    fn record(&self, update: StreamResponse, cursor: u64) {
        let mut state = self.state.lock().expect("task mutex poisoned");
        if state.snapshot.terminal() {
            return;
        }
        state.cursor = cursor;
        match update {
            StreamResponse::Task(_) => {}
            StreamResponse::StatusUpdate(update) => self.finish(&mut state, update.status),
            StreamResponse::ArtifactUpdate(update) => {
                if update.last_chunk {
                    state
                        .finished_artifacts
                        .insert(update.artifact.artifact_id.clone());
                }
                let artifacts = state.snapshot.artifacts.get_or_insert_with(Vec::new);
                if let Some(artifact) = artifacts
                    .iter_mut()
                    .find(|artifact| artifact.artifact_id == update.artifact.artifact_id)
                {
                    if update.append {
                        artifact.parts.extend(update.artifact.parts.iter().cloned());
                    } else {
                        *artifact = update.artifact.clone();
                    }
                } else {
                    artifacts.push(update.artifact.clone());
                }
                state.updated_at = self.sequence.fetch_add(1, Ordering::Relaxed);
                self.persist(&state);
                let _ = self.updates.send(StreamResponse::ArtifactUpdate(update));
            }
        }
    }

    fn persist(&self, state: &TaskStateData) {
        if let Some(db) = &self.db {
            if let Err(error) = db.save(
                &state.snapshot.task.id,
                &state.snapshot,
                state.updated_at,
                state.cursor,
            ) {
                tracing::error!(%error, task_id=%state.snapshot.task.id, "persist A2A projection");
            }
        }
    }

    fn finish(&self, state: &mut TaskStateData, mut status: TaskStatus) {
        state.status_time = Utc::now();
        status.timestamp = Some(timestamp(state.status_time));
        state.snapshot.task.status = status;
        state.updated_at = self.sequence.fetch_add(1, Ordering::Relaxed);
        self.persist(state);
        let _ = self.updates.send(status_update(&state.snapshot.task));
        self.completed.send_replace(true);
    }

    pub fn subscription(&self) -> TaskSubscription {
        let state = self.state.lock().expect("task mutex poisoned");
        TaskSubscription {
            initial: Some(state.snapshot.clone()),
            updates: self.updates.subscribe(),
            replay: Vec::new().into_iter(),
        }
    }

    fn recover_lagged(&self, subscription: &mut TaskSubscription) {
        let state = self.state.lock().expect("task mutex poisoned");
        let task = &state.snapshot.task;
        let mut replay: Vec<_> = state
            .snapshot
            .artifacts
            .iter()
            .flatten()
            .map(|artifact| {
                StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                    task_id: task.id.clone(),
                    context_id: task.context_id.clone(),
                    artifact: artifact.clone(),
                    append: false,
                    last_chunk: state.finished_artifacts.contains(&artifact.artifact_id),
                })
            })
            .collect();
        if state.snapshot.terminal() {
            replay.push(status_update(task));
        }
        subscription.replay = replay.into_iter();
        subscription.updates = self.updates.subscribe();
    }
}

fn status_update(task: &Task) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task.id.clone(),
        context_id: task.context_id.clone(),
        status: task.status.clone(),
    })
}

fn status(state: TaskState, time: DateTime<Utc>) -> TaskStatus {
    TaskStatus {
        state,
        message: None,
        timestamp: Some(timestamp(time)),
    }
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase", untagged)]
pub(crate) enum TaskFrame {
    Snapshot { task: TaskSnapshot },
    Update(StreamResponse),
}

pub(crate) struct TaskSubscription {
    initial: Option<TaskSnapshot>,
    updates: broadcast::Receiver<StreamResponse>,
    replay: std::vec::IntoIter<StreamResponse>,
}

impl TaskSubscription {
    pub fn initial_snapshot(&self) -> &TaskSnapshot {
        self.initial.as_ref().expect("subscription has snapshot")
    }

    pub fn terminal(&self) -> bool {
        self.initial.as_ref().is_some_and(TaskSnapshot::terminal)
    }

    pub fn events(
        self,
        task: Arc<TrackedTask>,
        cancel_on_drop: Option<CancelOnDrop>,
    ) -> impl Stream<Item = Result<TaskFrame, ApiError>> + Send {
        stream::unfold(
            (self, task, cancel_on_drop, false),
            |(mut sub, task, guard, done)| async move {
                if done {
                    return None;
                }
                if let Some(initial) = sub.initial.take() {
                    let done = initial.terminal();
                    return Some((
                        Ok(TaskFrame::Snapshot { task: initial }),
                        (sub, task, guard, done),
                    ));
                }
                loop {
                    let update = if let Some(update) = sub.replay.next() {
                        update
                    } else {
                        match sub.updates.recv().await {
                            Ok(update) => update,
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                task.recover_lagged(&mut sub);
                                continue;
                            }
                            Err(broadcast::error::RecvError::Closed) => return None,
                        }
                    };
                    let done = matches!(update, StreamResponse::StatusUpdate(_));
                    return Some((Ok(TaskFrame::Update(update)), (sub, task, guard, done)));
                }
            },
        )
    }
}

pub(crate) struct CancelOnDrop(pub Arc<TrackedTask>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self.0.cancel();
    }
}
