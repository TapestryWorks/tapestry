use std::sync::Arc;

use tapestry_protocol::{
    Command, ErrorEvent, EventMsg, SessionConfiguredEvent, SessionSettings, Submission,
    TurnAbortReason, TurnAbortedEvent, TurnId,
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::clock::Clock;
use crate::engine::AgentEngine;
use crate::error::CoreError;
use crate::recorder::Recorder;
use crate::session::identity::ACTIVE_TURN;
use crate::session::restore;
use crate::session::TurnIdentity;

pub(super) const DEFAULT_CHANNEL_CAPACITY: usize = 64;

/// Per-session session state owned by the worker task. History is not kept
/// here: it is the projection of the event log, owned by the [`Recorder`].
#[derive(Default)]
struct SessionState {
    /// Accumulated `UpdateSettings`, kept as raw `SessionSettings`: the engine
    /// re-resolves the effective config (including engine defaults and the
    /// selected profile) every turn.
    settings: SessionSettings,
    configured: bool,
    active_turn: Option<TurnId>,
}

/// Merge `update` onto `base`: only fields set in `update` change, matching
/// [`crate::AgentConfig::apply_settings`]'s "last write wins per field" semantics
/// but kept as raw, optional `SessionSettings` (no built-in defaults applied).
fn merge_settings(base: &mut SessionSettings, update: &SessionSettings) {
    macro_rules! merge_field {
        ($field:ident) => {
            if update.$field.is_some() {
                base.$field = update.$field.clone();
            }
        };
    }
    merge_field!(model);
    merge_field!(system_prompt);
    merge_field!(max_tool_iterations);
    merge_field!(agent_name);
    merge_field!(include_time_context);
    merge_field!(memory_compression);
    merge_field!(personal_memory);
}

fn validate_user_name(name: &str) -> Result<(), CoreError> {
    if name.trim().is_empty() {
        return Err(CoreError::InvalidInput("name must not be empty".into()));
    }
    if name.contains(['\n', '\r']) {
        return Err(CoreError::InvalidInput(
            "name must not contain line breaks".into(),
        ));
    }
    Ok(())
}
/// The session's turn driver: a shared [`AgentEngine`], resolved fresh every
/// turn for the session's optional profile.
pub(super) struct Backend {
    pub(super) engine: Arc<AgentEngine>,
    pub(super) profile: Option<String>,
    pub(super) clock: Arc<dyn Clock>,
}

pub(super) async fn run_session_loop(
    mut submission_rx: mpsc::Receiver<Submission>,
    mut recorder: Recorder,
    backend: Backend,
) {
    let mut session = SessionState::default();

    while let Some(submission) = submission_rx.recv().await {
        debug!(submission_id = %submission.id, "processing submission");
        recorder.begin_submission(submission.id);

        let result =
            process_submission(&backend, &mut session, &mut recorder, submission.command).await;

        match result {
            Ok(()) => {}
            // Record an error with the turn id of the failed submission when
            // the store still accepts writes; otherwise keep the append error.
            Err(err) => {
                let message = err.to_string();
                if let Err(err) = recorder
                    .record(EventMsg::Error(ErrorEvent { message }))
                    .await
                {
                    warn!(?err, submission_id = %submission.id, "failed to record error");
                }
            }
        }
    }
}

async fn process_submission(
    backend: &Backend,
    session: &mut SessionState,
    recorder: &mut Recorder,
    command: Command,
) -> Result<(), CoreError> {
    match command {
        Command::UpdateSettings { settings } => {
            if settings
                .memory_compression
                .is_some_and(|policy| !policy.is_valid())
            {
                return Err(CoreError::InvalidInput(
                    "memory compression requires 0 < target_bytes < trigger_bytes".into(),
                ));
            }
            if session.configured {
                merge_settings(&mut session.settings, &settings);
            } else {
                // Commit the first settings only once `SessionConfigured` is
                // recorded, so a failed confirmation can be retried cleanly.
                let mut merged = session.settings.clone();
                merge_settings(&mut merged, &settings);
                let resources = backend
                    .engine
                    .resolve(backend.profile.as_deref(), &merged)?;
                let session_id = recorder.session_id();
                recorder
                    .record(EventMsg::SessionConfigured(SessionConfiguredEvent {
                        session_id,
                        model: resources.config.model.clone(),
                    }))
                    .await?;
                session.settings = merged;
                session.configured = true;
            }
        }
        Command::Interrupt => {
            recorder.set_turn(session.active_turn.take());
            recorder
                .record(EventMsg::TurnAborted(TurnAbortedEvent {
                    reason: TurnAbortReason::Interrupted,
                    message: Some("interrupted by client".into()),
                }))
                .await?;
        }
        Command::StartTurn {
            content,
            name,
            turn_id,
        } => {
            if !session.configured {
                return Err(CoreError::NotConfigured);
            }
            if session.active_turn.is_some() {
                return Err(CoreError::TurnInProgress);
            }
            if let Some(name) = &name {
                validate_user_name(name)?;
            }

            if let Some(id) = turn_id.filter(|_| recorder.managed()) {
                restore::ensure_task_is_new(&recorder.events().await?, id)?;
            }
            let turn_id = turn_id.unwrap_or_else(TurnId::new);
            let resources = backend
                .engine
                .resolve(backend.profile.as_deref(), &session.settings)?;
            session.active_turn = Some(turn_id);
            let identity = TurnIdentity {
                session_id: recorder.session_id(),
                task_id: turn_id,
            };
            let run_result = ACTIVE_TURN
                .scope(
                    identity,
                    backend.engine.forward(
                        recorder,
                        turn_id,
                        content,
                        name,
                        resources,
                        backend.clock.as_ref(),
                    ),
                )
                .await;
            session.active_turn.take();
            run_result?;
        }
    }

    Ok(())
}
