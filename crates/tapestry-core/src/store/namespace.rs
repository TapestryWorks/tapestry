use std::sync::Arc;

use async_trait::async_trait;
use tapestry_protocol::{Event, SessionId};
use uuid::Uuid;

use super::store_trait::{
    EventStore, EventSubscription, NewEvent, SessionLease, SubscriptionSource,
};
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

    fn key(&self, session: SessionId) -> SessionId {
        SessionId::from_uuid(Uuid::new_v5(&self.namespace, session.as_uuid().as_bytes()))
    }
}

fn logical(mut event: Event, session: SessionId) -> Event {
    event.session_id = session;
    event
}

#[async_trait]
impl EventStore for NamespacedEventStore {
    async fn acquire_session(&self, session: SessionId) -> Result<SessionLease, CoreError> {
        self.inner.acquire_session(self.key(session)).await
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
        self.inner
            .append_leased(self.key(session), event, lease)
            .await
            .map(|event| logical(event, session))
    }

    async fn read_after(&self, session: SessionId, after: u64) -> Result<Vec<Event>, CoreError> {
        Ok(self
            .inner
            .read_after(self.key(session), after)
            .await?
            .into_iter()
            .map(|event| logical(event, session))
            .collect())
    }

    async fn read_before(
        &self,
        session: SessionId,
        before: u64,
        limit: usize,
    ) -> Result<Vec<Event>, CoreError> {
        Ok(self
            .inner
            .read_before(self.key(session), before, limit)
            .await?
            .into_iter()
            .map(|event| logical(event, session))
            .collect())
    }

    async fn subscribe(
        &self,
        session: SessionId,
        after: u64,
    ) -> Result<EventSubscription, CoreError> {
        let inner = self.inner.subscribe(self.key(session), after).await?;
        Ok(EventSubscription::new(NamespacedSubscription {
            inner,
            session,
        }))
    }
}

struct NamespacedSubscription {
    inner: EventSubscription,
    session: SessionId,
}

#[async_trait]
impl SubscriptionSource for NamespacedSubscription {
    async fn next(&mut self) -> Option<Result<Event, CoreError>> {
        self.inner
            .next()
            .await
            .map(|result| result.map(|event| logical(event, self.session)))
    }
}
