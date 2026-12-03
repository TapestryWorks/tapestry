use std::sync::Arc;

use async_trait::async_trait;
use tapestry_protocol::{Event, ThreadId};
use uuid::Uuid;

use super::port::{EventStore, EventSubscription, NewEvent, SessionLease, SubscriptionSource};
use crate::CoreError;

/// Isolates agent/principal histories in a shared store without changing the
/// session ID exposed to clients and downstream agents.
pub struct NamespacedEventStore {
    inner: Arc<dyn EventStore>,
    namespace: Uuid,
}

impl NamespacedEventStore {
    pub fn new(inner: Arc<dyn EventStore>, namespace: &str) -> Self {
        Self {
            inner,
            namespace: Uuid::new_v5(&Uuid::NAMESPACE_OID, namespace.as_bytes()),
        }
    }

    fn key(&self, thread: ThreadId) -> ThreadId {
        ThreadId::from_uuid(Uuid::new_v5(&self.namespace, thread.as_uuid().as_bytes()))
    }
}

fn logical(mut event: Event, thread: ThreadId) -> Event {
    event.thread_id = thread;
    event
}

#[async_trait]
impl EventStore for NamespacedEventStore {
    async fn acquire_session(&self, thread: ThreadId) -> Result<SessionLease, CoreError> {
        self.inner.acquire_session(self.key(thread)).await
    }

    async fn append(&self, thread: ThreadId, event: NewEvent) -> Result<Event, CoreError> {
        self.append_leased(thread, event, None).await
    }

    async fn append_leased(
        &self,
        thread: ThreadId,
        event: NewEvent,
        lease: Option<SessionLease>,
    ) -> Result<Event, CoreError> {
        self.inner
            .append_leased(self.key(thread), event, lease)
            .await
            .map(|event| logical(event, thread))
    }

    async fn read_after(&self, thread: ThreadId, after: u64) -> Result<Vec<Event>, CoreError> {
        Ok(self
            .inner
            .read_after(self.key(thread), after)
            .await?
            .into_iter()
            .map(|event| logical(event, thread))
            .collect())
    }

    async fn read_before(
        &self,
        thread: ThreadId,
        before: u64,
        limit: usize,
    ) -> Result<Vec<Event>, CoreError> {
        Ok(self
            .inner
            .read_before(self.key(thread), before, limit)
            .await?
            .into_iter()
            .map(|event| logical(event, thread))
            .collect())
    }

    async fn subscribe(
        &self,
        thread: ThreadId,
        after: u64,
    ) -> Result<EventSubscription, CoreError> {
        let inner = self.inner.subscribe(self.key(thread), after).await?;
        Ok(EventSubscription::new(NamespacedSubscription {
            inner,
            thread,
        }))
    }
}

struct NamespacedSubscription {
    inner: EventSubscription,
    thread: ThreadId,
}

#[async_trait]
impl SubscriptionSource for NamespacedSubscription {
    async fn next(&mut self) -> Option<Result<Event, CoreError>> {
        self.inner
            .next()
            .await
            .map(|result| result.map(|event| logical(event, self.thread)))
    }
}
