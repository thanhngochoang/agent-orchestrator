//! Restarting a run whose supervisor died (`herd resume`, M6).
//!
//! The supervisor side lives in [`crate::supervisor`]: a run with
//! `resumes > 0` reuses its worktree and continues its CLI session with
//! [`RESUME_PROMPT`] as the first turn.

/// The first turn of a resumed run (plus the kind's `PROMPT_SUFFIX`).
pub const RESUME_PROMPT: &str = "herd: your previous session was interrupted because herd's supervisor stopped. Continue the task where you left off; your earlier changes are still in this worktree.";
