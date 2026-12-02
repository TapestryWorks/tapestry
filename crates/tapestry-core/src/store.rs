//! Event log storage: public facade for the application port and its adapters.

mod backends;
mod namespace;
pub(crate) mod port;

pub use backends::in_memory::InMemoryEventStore;
pub use backends::sqlite::SqliteEventStore;
pub use namespace::NamespacedEventStore;
pub use port::{EventStore, EventSubscription, NewEvent, SessionLease, SubscriptionSource};

/// Test backend that can be told to start rejecting appends.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tapestry_protocol::{Event, ThreadId};

    use crate::error::CoreError;

    use super::*;

    #[derive(Default)]
    pub(crate) struct FlakyStore {
        inner: InMemoryEventStore,
        /// Appends still allowed before failing; `None` never fails.
        remaining: Mutex<Option<usize>>,
        fail_once_after: Mutex<Option<usize>>,
        read_failures: Mutex<usize>,
    }

    impl FlakyStore {
        /// Allow `n` more appends, then reject every later one.
        pub(crate) fn fail_after(&self, n: usize) {
            *self.remaining.lock().unwrap() = Some(n);
        }

        pub(crate) fn heal(&self) {
            *self.remaining.lock().unwrap() = None;
        }

        pub(crate) fn fail_once_after(&self, n: usize) {
            *self.fail_once_after.lock().unwrap() = Some(n);
        }

        pub(crate) fn fail_next_read(&self) {
            *self.read_failures.lock().unwrap() = 1;
        }
    }

    #[async_trait]
    impl EventStore for FlakyStore {
        async fn append(&self, thread: ThreadId, event: NewEvent) -> Result<Event, CoreError> {
            let fail_once = {
                let mut remaining = self.fail_once_after.lock().unwrap();
                match *remaining {
                    Some(0) => {
                        *remaining = None;
                        true
                    }
                    Some(count) => {
                        *remaining = Some(count - 1);
                        false
                    }
                    None => false,
                }
            };
            if fail_once {
                return Err(CoreError::EventStore("disk full".into()));
            }
            if let Some(remaining) = self.remaining.lock().unwrap().as_mut() {
                if *remaining == 0 {
                    return Err(CoreError::EventStore("disk full".into()));
                }
                *remaining -= 1;
            }
            self.inner.append(thread, event).await
        }

        async fn read_after(
            &self,
            thread: ThreadId,
            after_log_position: u64,
        ) -> Result<Vec<Event>, CoreError> {
            let should_fail = {
                let mut read_failures = self.read_failures.lock().unwrap();
                if *read_failures > 0 {
                    *read_failures -= 1;
                    true
                } else {
                    false
                }
            };
            if should_fail {
                return Err(CoreError::EventStore("read unavailable".into()));
            }
            self.inner.read_after(thread, after_log_position).await
        }

        async fn subscribe(
            &self,
            thread: ThreadId,
            after_log_position: u64,
        ) -> Result<EventSubscription, CoreError> {
            self.inner.subscribe(thread, after_log_position).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tapestry_protocol::{EventMsg, SubmissionId, ThreadId, WarningEvent};

    use super::*;

    fn new_event(n: usize) -> NewEvent {
        NewEvent {
            id: SubmissionId::new(),
            turn_id: None,
            timestamp_ms: n as u64,
            msg: EventMsg::Warning(WarningEvent {
                message: n.to_string(),
            }),
        }
    }

    async fn fill(store: &InMemoryEventStore, thread: ThreadId, n: usize) {
        for i in 0..n {
            store.append(thread, new_event(i)).await.unwrap();
        }
    }

    async fn take(sub: &mut EventSubscription, n: usize) -> Vec<u64> {
        let mut positions = Vec::new();
        for _ in 0..n {
            let event = tokio::time::timeout(Duration::from_secs(1), sub.next())
                .await
                .expect("subscription stalled")
                .unwrap()
                .unwrap();
            positions.push(event.log_position);
        }
        positions
    }

    #[tokio::test]
    async fn log_positions_are_contiguous_from_one() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        fill(&store, thread, 3).await;
        let events = store.read_after(thread, 0).await.unwrap();
        let positions: Vec<_> = events.iter().map(|e| e.log_position).collect();
        assert_eq!(positions, [1, 2, 3]);
        assert!(events.iter().all(|e| e.thread_id == thread));
        assert_eq!(events[2].timestamp_ms, 2);
    }

    #[tokio::test]
    async fn threads_are_independent() {
        let store = InMemoryEventStore::new();
        let (a, b) = (ThreadId::new(), ThreadId::new());
        for i in 0..3 {
            store.append(a, new_event(i)).await.unwrap();
            store.append(b, new_event(i)).await.unwrap();
        }
        for thread in [a, b] {
            let positions: Vec<_> = store
                .read_after(thread, 0)
                .await
                .unwrap()
                .iter()
                .map(|e| e.log_position)
                .collect();
            assert_eq!(positions, [1, 2, 3]);
        }
    }

    #[tokio::test]
    async fn read_after_cursor() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        fill(&store, thread, 10).await;
        let positions: Vec<_> = store
            .read_after(thread, 4)
            .await
            .unwrap()
            .iter()
            .map(|e| e.log_position)
            .collect();
        assert_eq!(positions, (5..=10).collect::<Vec<_>>());
        assert!(store.read_after(thread, 10).await.unwrap().is_empty());
        assert!(store.read_after(thread, 99).await.unwrap().is_empty());
        assert!(store
            .read_after(ThreadId::new(), 0)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn every_subscriber_receives_every_event() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        let mut first = store.subscribe(thread, 0).await.unwrap();
        let mut second = store.subscribe(thread, 0).await.unwrap();
        let writer = {
            let store = store.clone();
            tokio::spawn(async move { fill(&store, thread, 5).await })
        };
        assert_eq!(take(&mut first, 5).await, [1, 2, 3, 4, 5]);
        assert_eq!(take(&mut second, 5).await, [1, 2, 3, 4, 5]);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn late_subscriber_replays_then_follows() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        fill(&store, thread, 3).await;
        let mut sub = store.subscribe(thread, 0).await.unwrap();
        assert_eq!(take(&mut sub, 3).await, [1, 2, 3]);
        fill(&store, thread, 2).await;
        assert_eq!(take(&mut sub, 2).await, [4, 5]);

        let mut from_middle = store.subscribe(thread, 3).await.unwrap();
        assert_eq!(take(&mut from_middle, 2).await, [4, 5]);
    }

    #[tokio::test]
    async fn slow_subscriber_loses_nothing() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        let mut sub = store.subscribe(thread, 0).await.unwrap();
        fill(&store, thread, 200).await;
        assert_eq!(take(&mut sub, 200).await, (1..=200).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn subscription_ends_when_store_is_dropped() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        fill(&store, thread, 1).await;
        let mut sub = store.subscribe(thread, 0).await.unwrap();
        drop(store);
        assert!(sub.next().await.is_none());
    }

    #[tokio::test]
    async fn collect_events_for_stops_at_matching_terminal_event() {
        let store = InMemoryEventStore::new();
        let thread = ThreadId::new();
        let (a, b) = (SubmissionId::new(), SubmissionId::new());
        let error = |id| NewEvent {
            id,
            turn_id: None,
            timestamp_ms: 0,
            msg: EventMsg::Error(tapestry_protocol::ErrorEvent {
                message: "x".into(),
            }),
        };
        store.append(thread, error(a)).await.unwrap();
        store.append(thread, error(b)).await.unwrap();
        store.append(thread, new_event(0)).await.unwrap();
        let mut sub = store.subscribe(thread, 0).await.unwrap();
        let events = sub.collect_events_for(b).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].id, b);
        assert_eq!(take(&mut sub, 1).await, [3]);
    }
}
