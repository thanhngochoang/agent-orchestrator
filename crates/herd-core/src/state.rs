//! Run and task state machines.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    QuotaExhausted { retry_after_secs: Option<u64> },
    AuthExpired,
    ContextOverflow,
    ToolError,
    TaskFailed,
    SupervisorLost,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunState {
    Starting,
    Running,
    Waiting,
    Verifying,
    Done { verify_passed: Option<bool> },
    Failed(FailureKind),
    Aborted,
}

impl RunState {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            RunState::Done { .. } | RunState::Failed(_) | RunState::Aborted
        )
    }

    pub fn can_transition_to(&self, next: &RunState) -> bool {
        use RunState::*;
        let to_end = matches!(next, Failed(_) | Aborted);
        match self {
            Starting => matches!(next, Running) || to_end,
            Running => matches!(next, Waiting | Verifying | Done { .. }) || to_end,
            Waiting => matches!(next, Running) || to_end,
            Verifying => matches!(next, Done { .. }) || to_end,
            Done { .. } | Failed(_) | Aborted => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Pending,
    Running,
    Ready,
    Picked,
    Merged,
    Discarded,
    Blocked,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_state_transitions() {
        use RunState::*;
        assert!(Starting.can_transition_to(&Running));
        assert!(Running.can_transition_to(&Waiting));
        assert!(Waiting.can_transition_to(&Running));
        assert!(Running.can_transition_to(&Failed(FailureKind::SupervisorLost)));
        assert!(Verifying.can_transition_to(&Done {
            verify_passed: Some(true)
        }));
        assert!(
            !Done {
                verify_passed: None
            }
            .can_transition_to(&Running)
        );
        assert!(!Aborted.can_transition_to(&Running));
        assert!(!Starting.can_transition_to(&Verifying));
    }

    #[test]
    fn terminal_states_go_nowhere() {
        use RunState::*;
        let all = [
            Starting,
            Running,
            Waiting,
            Verifying,
            Done {
                verify_passed: None,
            },
            Failed(FailureKind::Unknown),
            Aborted,
        ];
        for s in all.iter().filter(|s| s.is_terminal()) {
            for n in &all {
                assert!(!s.can_transition_to(n), "{s:?} -> {n:?}");
            }
        }
        assert!(!Running.is_terminal());
    }
}
