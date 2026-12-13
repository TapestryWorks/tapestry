use std::sync::Arc;

use tapestry_protocol::SessionId;

use crate::clock::Clock;
use crate::engine::AgentEngine;
use crate::model::Llm;
use crate::session::{SessionBuilder, SessionHandle};
use crate::tool::Tools;
use tokio::task::{JoinError, JoinHandle};

/// A long-lived agent session: a submission queue in, an event log out.
pub struct TapestrySession {
    pub(super) session_id: SessionId,
    pub(super) handle: SessionHandle,
    pub(super) worker: JoinHandle<()>,
}

impl TapestrySession {
    /// Shortcut for a session backed by a minimal [`AgentEngine`] over `model`
    /// and `tools`: default configuration, the built-in `"react"` agent, no
    /// skills, middleware or MCP servers. Use [`AgentEngine::builder`] and
    /// [`AgentEngine::session_builder`] for anything more.
    pub fn builder(model: Arc<dyn Llm>, tools: Arc<Tools>) -> SessionBuilder {
        SessionBuilder::from_engine(AgentEngine::minimal(model, tools), None)
    }

    pub fn spawn(model: Arc<dyn Llm>, tools: Arc<Tools>) -> (Self, SessionHandle) {
        Self::builder(model, tools).spawn()
    }

    pub fn spawn_with_clock(
        model: Arc<dyn Llm>,
        tools: Arc<Tools>,
        clock: Arc<dyn Clock>,
    ) -> (Self, SessionHandle) {
        Self::builder(model, tools).clock(clock).spawn()
    }

    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Obtain a handle that can abort the worker, including an in-flight submission.
    pub fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.worker.abort_handle()
    }

    /// Wait for queued submissions to finish after closing the submission channel.
    /// Drop all external `SessionHandle` clones before calling.
    pub async fn join(self) -> Result<(), JoinError> {
        drop(self.handle);
        self.worker.await
    }

    pub fn handle(&self) -> SessionHandle {
        self.handle.clone()
    }
}
