//! Read-only, bounded event pages for reconnecting native clients.

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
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
    if state.require_principal && principal.is_none() {
        return Err(ApiError {
            status: StatusCode::UNAUTHORIZED,
            message: "verified session principal required".into(),
        });
    }
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::bad_request("limit must be between 1 and 200"));
    }
    let namespace = state.native_namespace(principal.map(|Extension(value)| value.0))?;
    let store = NamespacedEventStore::new(state.store, &namespace);
    let head = store
        .read_before(session, u64::MAX, 1)
        .await
        .map_err(|_| ApiError::internal())?
        .first()
        .map(|event| event.log_position)
        .ok_or_else(|| ApiError {
            status: StatusCode::NOT_FOUND,
            message: "session not found".into(),
        })?;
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
        if let EventMsg::Error(error) = &mut event.msg {
            error.message = "agent turn failed".into();
        }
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
