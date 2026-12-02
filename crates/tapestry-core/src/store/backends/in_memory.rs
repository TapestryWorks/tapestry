use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock, Weak};

use async_trait::async_trait;
use tapestry_protocol::{Event, ThreadId};
use tokio::sync::watch;

use crate::error::CoreError;
use crate::store::port::{EventStore, EventSubscription, NewEvent, SubscriptionSource};

struct ThreadLog {
    events: Vec<Event>,
    /// Latest log position; wakes subscribers on append.
    notify: watch::Sender<u64>,
}

impl ThreadLog {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            notify: watch::channel(0).0,
        }
    }

    fn after(&self, after_log_position: u64) -> &[Event] {
        // Log positions start at 1 and have no gaps, so they map directly to indices.
        let start = usize::try_from(after_log_position)
            .unwrap_or(usize::MAX)
            .min(self.events.len());
        &self.events[start..]
    }
}

#[derive(Default)]
struct Inner {
    threads: RwLock<HashMap<ThreadId, ThreadLog>>,
}

/// Default backend: keeps every thread's log in memory, unbounded.
///
/// Subscriptions end (yield `None`) once every clone of the store is dropped.
#[derive(Clone, Default)]
pub struct InMemoryEventStore {
    inner: Arc<Inner>,
}

impl InMemoryEventStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl EventStore for InMemoryEventStore {
    async fn append(&self, thread: ThreadId, event: NewEvent) -> Result<Event, CoreError> {
        let mut threads = self
            .inner
            .threads
            .write()
            .map_err(|_| CoreError::EventStore("lock poisoned".into()))?;
        let log = threads.entry(thread).or_insert_with(ThreadLog::new);
        let log_position = log.events.len() as u64 + 1;
        let event = Event {
            id: event.id,
            log_position,
            thread_id: thread,
            turn_id: event.turn_id,
            timestamp_ms: event.timestamp_ms,
            msg: event.msg,
        };
        log.events.push(event.clone());
        log.notify.send_replace(event.log_position);
        Ok(event)
    }

    async fn read_after(
        &self,
        thread: ThreadId,
        after_log_position: u64,
    ) -> Result<Vec<Event>, CoreError> {
        let threads = self
            .inner
            .threads
            .read()
            .map_err(|_| CoreError::EventStore("lock poisoned".into()))?;
        Ok(threads
            .get(&thread)
            .map(|log| log.after(after_log_position).to_vec())
            .unwrap_or_default())
    }

    async fn read_before(
        &self,
        thread: ThreadId,
        before_log_position: u64,
        limit: usize,
    ) -> Result<Vec<Event>, CoreError> {
        let threads = self
            .inner
            .threads
            .read()
            .map_err(|_| CoreError::EventStore("lock poisoned".into()))?;
        let Some(log) = threads.get(&thread) else {
            return Ok(Vec::new());
        };
        let end = usize::try_from(before_log_position.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .min(log.events.len());
        Ok(log.events[end.saturating_sub(limit)..end]
            .iter()
            .rev()
            .cloned()
            .collect())
    }

    async fn subscribe(
        &self,
        thread: ThreadId,
        after_log_position: u64,
    ) -> Result<EventSubscription, CoreError> {
        let mut threads = self
            .inner
            .threads
            .write()
            .map_err(|_| CoreError::EventStore("lock poisoned".into()))?;
        let changed = threads
            .entry(thread)
            .or_insert_with(ThreadLog::new)
            .notify
            .subscribe();
        Ok(EventSubscription::new(InMemorySubscription {
            inner: Arc::downgrade(&self.inner),
            thread,
            cursor: after_log_position,
            buffer: VecDeque::new(),
            changed,
        }))
    }
}

struct InMemorySubscription {
    inner: Weak<Inner>,
    thread: ThreadId,
    cursor: u64,
    buffer: VecDeque<Event>,
    changed: watch::Receiver<u64>,
}

#[async_trait]
impl SubscriptionSource for InMemorySubscription {
    async fn next(&mut self) -> Option<Result<Event, CoreError>> {
        loop {
            if let Some(event) = self.buffer.pop_front() {
                self.cursor = event.log_position;
                return Some(Ok(event));
            }
            {
                let inner = self.inner.upgrade()?;
                // Mark the current version seen before reading, so an append
                // racing with this read still wakes `changed()` below.
                self.changed.borrow_and_update();
                let threads = match inner.threads.read() {
                    Ok(threads) => threads,
                    Err(_) => return Some(Err(CoreError::EventStore("lock poisoned".into()))),
                };
                if let Some(log) = threads.get(&self.thread) {
                    self.buffer.extend(log.after(self.cursor).iter().cloned());
                }
            }
            if self.buffer.is_empty() && self.changed.changed().await.is_err() {
                return None;
            }
        }
    }
}
