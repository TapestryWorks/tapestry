use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{stream, Stream, StreamExt};
use serde::Serialize;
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
}

#[derive(Clone, Serialize)]
pub(crate) struct TaskSnapshot {
    #[serde(flatten)]
    pub task: Task,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifacts: Option<Vec<Artifact>>,
}

pub(crate) struct TrackedTask {
    owner: Option<A2aTaskPrincipal>,
    abort: AbortHandle,
    state: Mutex<TaskStateData>,
    completed: watch::Sender<bool>,
    updates: broadcast::Sender<StreamResponse>,
    sequence: Arc<AtomicU64>,
}

struct TaskStateData {
    snapshot: TaskSnapshot,
    updated_at: u64,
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
    pub fn insert(
        &self,
        id: TurnId,
        owner: Option<A2aTaskPrincipal>,
        turn: &Turn,
    ) -> Option<Arc<TrackedTask>> {
        let mut tasks = self.tasks.lock().expect("task store mutex poisoned");
        if tasks.len() == MAX_TASKS {
            let oldest = tasks
                .iter()
                .filter_map(|(id, task)| {
                    let state = task.state.lock().expect("task mutex poisoned");
                    state.snapshot.terminal().then_some((*id, state.updated_at))
                })
                .min_by_key(|(_, updated_at)| *updated_at)?
                .0;
            tasks.remove(&oldest);
        }
        let now = Utc::now();
        let task = Arc::new(TrackedTask {
            owner,
            abort: turn.abort_handle(),
            state: Mutex::new(TaskStateData {
                snapshot: TaskSnapshot {
                    task: Task {
                        id: id.to_string(),
                        context_id: turn.session_id.to_string(),
                        status: status(TaskState::Working, now),
                    },
                    artifacts: Some(Vec::new()),
                },
                updated_at: self.updates.fetch_add(1, Ordering::Relaxed),
                status_time: now,
                finished_artifacts: HashSet::new(),
            }),
            completed: watch::channel(false).0,
            updates: broadcast::channel(BUFFERED_UPDATES).0,
            sequence: self.updates.clone(),
        });
        tasks.insert(id, task.clone());
        Some(task)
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

    pub fn cancel(&self) -> Option<TaskSnapshot> {
        let mut state = self.state.lock().expect("task mutex poisoned");
        match state.snapshot.task.status.state {
            TaskState::Working => {
                self.abort.abort();
                self.finish(&mut state, status(TaskState::Canceled, Utc::now()));
            }
            TaskState::Canceled => {}
            _ => return None,
        }
        Some(state.snapshot.clone())
    }

    pub async fn run(self: Arc<Self>, turn: Turn) {
        let mut events = Box::pin(turn.events());
        let mut adapter = A2aAdapter::new();
        while let Some(Ok(event)) = events.next().await {
            for update in adapter.adapt(&event) {
                self.record(update);
            }
        }
        let mut state = self.state.lock().expect("task mutex poisoned");
        if !state.snapshot.terminal() {
            self.finish(&mut state, status(TaskState::Failed, Utc::now()));
        }
    }

    fn record(&self, update: StreamResponse) {
        let mut state = self.state.lock().expect("task mutex poisoned");
        if state.snapshot.terminal() {
            return;
        }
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
                let _ = self.updates.send(StreamResponse::ArtifactUpdate(update));
            }
        }
    }

    fn finish(&self, state: &mut TaskStateData, mut status: TaskStatus) {
        state.status_time = Utc::now();
        status.timestamp = Some(timestamp(state.status_time));
        state.snapshot.task.status = status;
        state.updated_at = self.sequence.fetch_add(1, Ordering::Relaxed);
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
        self.0.cancel();
    }
}
