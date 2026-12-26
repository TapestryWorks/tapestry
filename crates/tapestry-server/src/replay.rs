//! Read-only, bounded event pages for reconnecting native clients.

use std::convert::Infallible;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Extension, Json,
};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tapestry_core::{EventStore, NamespacedEventStore};
use tapestry_protocol::{Event, EventMsg, SessionId};

use crate::{ApiError, NativeSessionPrincipal, ServerState};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 200;

#[derive(Deserialize)]
pub(crate) struct ReplayQuery {
    #[serde(default)]
    after: u64,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct EventPage {
    events: Vec<Event>,
    next_after: u64,
    head: u64,
    has_more: bool,
}

pub(crate) async fn native_events(
    State(state): State<ServerState>,
    principal: Option<Extension<NativeSessionPrincipal>>,
    Path(session): Path<SessionId>,
    Query(query): Query<ReplayQuery>,
) -> Result<Response, ApiError> {
    let store = native_store(state, principal)?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::bad_request("limit must be between 1 and 200"));
    }
    let head = committed_head(&store, session).await?;
    if query.after > head {
        return Err(ApiError::bad_request("cursor is ahead of the event log"));
    }

    // Positions start at one and are contiguous. Capture the visible head
    // first; later concurrent appends belong to a subsequent request. Use
    // the existing indexed reverse read to avoid loading the entire history.
    let end = query.after.saturating_add(limit as u64).min(head);
    let count = (end - query.after) as usize;
    let mut events = if count == 0 {
        Vec::new()
    } else {
        let before = end.checked_add(1).ok_or_else(ApiError::internal)?;
        store
            .read_before(session, before, count)
            .await
            .map_err(|_| ApiError::internal())?
    };
    events.reverse();
    if events.len() != count
        || events.iter().enumerate().any(|(index, event)| {
            event.session_id != session || event.log_position != query.after + index as u64 + 1
        })
    {
        return Err(ApiError::internal());
    }
    for event in &mut events {
        redact(event);
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(EventPage {
            events,
            next_after: end,
            head,
            has_more: end < head,
        }),
    )
        .into_response())
}

fn native_store(
    state: ServerState,
    principal: Option<Extension<NativeSessionPrincipal>>,
) -> Result<NamespacedEventStore, ApiError> {
    if state.require_principal && principal.is_none() {
        return Err(ApiError {
            status: StatusCode::UNAUTHORIZED,
            message: "verified session principal required".into(),
        });
    }
    let namespace = state.native_namespace(principal.map(|Extension(value)| value.0))?;
    Ok(NamespacedEventStore::new(state.store, &namespace))
}

async fn committed_head(store: &NamespacedEventStore, session: SessionId) -> Result<u64, ApiError> {
    store
        .read_before(session, u64::MAX, 1)
        .await
        .map_err(|_| ApiError::internal())?
        .first()
        .map(|event| event.log_position)
        .ok_or_else(|| ApiError {
            status: StatusCode::NOT_FOUND,
            message: "session not found".into(),
        })
}

fn redact(event: &mut Event) {
    if let EventMsg::Error(error) = &mut event.msg {
        error.message = "agent turn failed".into();
    }
}

#[derive(Deserialize)]
pub(crate) struct FollowQuery {
    #[serde(default)]
    after: u64,
}

/// Stream committed session events and follow later appends. The observer
/// retains the store and never acquires an execution lease or starts a turn.
pub(crate) async fn native_event_stream(
    State(state): State<ServerState>,
    principal: Option<Extension<NativeSessionPrincipal>>,
    Path(session): Path<SessionId>,
    Query(query): Query<FollowQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let store = native_store(state, principal)?;
    // EventSource reconnects with the same URL and a newer Last-Event-ID.
    let after = match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| ApiError::bad_request("invalid Last-Event-ID"))?,
        None => query.after,
    };
    if after > committed_head(&store, session).await? {
        return Err(ApiError::bad_request("cursor is ahead of the event log"));
    }
    // subscribe replays from the exclusive cursor before following live
    // changes, so appends between the head check and subscribe are not lost.
    let subscription = store
        .subscribe(session, after)
        .await
        .map_err(|_| ApiError::internal())?;
    let events = stream::unfold(
        Some((store, subscription, after)),
        move |state| async move {
            let (store, mut subscription, cursor) = state?;
            let event = match subscription.next().await? {
                Ok(event) => event,
                Err(_) => return Some((Ok::<_, Infallible>(super::sse_error()), None)),
            };
            if event.session_id != session || cursor.checked_add(1) != Some(event.log_position) {
                return Some((Ok::<_, Infallible>(super::sse_error()), None));
            }
            let mut event = event;
            redact(&mut event);
            let position = event.log_position;
            match SseEvent::default()
                .id(position.to_string())
                .json_data(event)
            {
                Ok(frame) => Some((Ok(frame), Some((store, subscription, position)))),
                Err(_) => Some((Ok(super::sse_error()), None)),
            }
        },
    );
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response())
}
