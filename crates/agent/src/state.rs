//! Explicit lifecycle state machine for one agent session.

use serde::{Deserialize, Serialize};

use crate::error::AgentError;

/// Lifecycle state of one in-memory agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Session accepted but not started.
    Created,
    /// Planner or tool execution is active.
    Running,
    /// Waiting for a local approval decision.
    AwaitingApproval,
    /// Cancellation was requested and cleanup is in progress.
    Cancelling,
    /// Session completed with a final assistant answer.
    Completed,
    /// Session failed with a structured error.
    Failed,
    /// Session finished because it was cancelled.
    Cancelled,
}

impl SessionState {
    /// Returns the lowercase protocol name for this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns whether this state is terminal.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Created,
                Self::Running | Self::Failed | Self::Cancelled
            ) | (
                Self::Running,
                Self::AwaitingApproval
                    | Self::Completed
                    | Self::Failed
                    | Self::Cancelling
                    | Self::Cancelled
            ) | (
                Self::AwaitingApproval,
                Self::Running | Self::Failed | Self::Cancelling | Self::Cancelled
            ) | (Self::Cancelling, Self::Cancelled | Self::Failed)
        )
    }
}

impl std::fmt::Display for SessionState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Small validated state machine owned by one agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateMachine {
    state: SessionState,
}

impl Default for StateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl StateMachine {
    /// Creates a new state machine in [`SessionState::Created`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SessionState::Created,
        }
    }

    /// Returns the current state.
    #[must_use]
    pub const fn state(self) -> SessionState {
        self.state
    }

    /// Attempts a validated transition and returns the new state.
    pub fn transition(&mut self, next: SessionState) -> Result<SessionState, AgentError> {
        if !self.state.can_transition_to(next) {
            return Err(AgentError::InvalidState {
                from: self.state,
                to: next,
            });
        }
        self.state = next;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionState, StateMachine};
    use crate::error::AgentError;

    #[test]
    fn valid_lifecycle_transitions_are_accepted() {
        let mut machine = StateMachine::new();
        assert_eq!(machine.state(), SessionState::Created);
        machine.transition(SessionState::Running).unwrap();
        machine.transition(SessionState::AwaitingApproval).unwrap();
        machine.transition(SessionState::Running).unwrap();
        assert_eq!(
            machine.transition(SessionState::Completed).unwrap(),
            SessionState::Completed
        );
        assert!(machine.state().is_terminal());
    }

    #[test]
    fn terminal_and_skipped_transitions_are_rejected() {
        let mut machine = StateMachine::new();
        assert!(matches!(
            machine.transition(SessionState::Completed),
            Err(AgentError::InvalidState {
                from: SessionState::Created,
                to: SessionState::Completed
            })
        ));
        machine.transition(SessionState::Running).unwrap();
        machine.transition(SessionState::Cancelling).unwrap();
        machine.transition(SessionState::Cancelled).unwrap();
        assert!(machine.transition(SessionState::Running).is_err());
    }

    #[test]
    fn cancellation_from_every_active_state_is_valid() {
        let mut created = StateMachine::new();
        created.transition(SessionState::Cancelled).unwrap();
        for state in [SessionState::Running, SessionState::AwaitingApproval] {
            let mut machine = StateMachine { state };
            machine.transition(SessionState::Cancelling).unwrap();
            machine.transition(SessionState::Cancelled).unwrap();
        }
    }
}
