//! In-flight command tracking for modal submits.
//!
//! The design rule for command failures: **an error is shown where the
//! user is looking, and it persists until read** (no toasts). For a
//! modal-initiated command that means the modal stays open until the
//! server's result arrives — submit disabled while pending, inline
//! error on failure, close on success.
//!
//! The backend folds every `CommandResult` (and `PermissionDenied`)
//! into [`State::command_results`] with a monotonic sequence number.
//! A modal arms a [`PendingCommands`] against the seq at submit time
//! and polls it each frame ([`PendingCommands::poll`]); correlation is
//! by server command name — one submit in flight per modal, no
//! protocol change needed. `PermissionDenied` replies carry no command
//! name, so an armed watcher attributes them to its own in-flight
//! submit (the only command the user can have fired from behind the
//! modal scrim).
//!
//! A ~5s timeout covers the dead-connection case: the modal shows
//! "Server didn't respond", re-enables submit, and stays open.

use std::time::{Duration, Instant};

use rumble_client::{Command, State};

/// How long to wait for a `CommandResult` before declaring the server
/// unresponsive and re-enabling the modal's submit control.
pub const RESULT_TIMEOUT: Duration = Duration::from_secs(5);

/// While a submit is pending the modal schedules repaints at this
/// cadence so the timeout fires without user input.
pub const PENDING_REDRAW: Duration = Duration::from_millis(250);

/// One modal's in-flight submit: the set of command names it fired
/// (usually one; the room editor can fire up to three) and the
/// `command_result_seq` high-water mark at submit time.
#[derive(Debug, Clone)]
pub struct PendingCommands {
    /// Server command names still awaiting a successful result.
    expect: Vec<&'static str>,
    /// Only results with `seq > after_seq` belong to this submit.
    /// Advanced as records are consumed so a poll never re-reads.
    after_seq: u64,
    started: Instant,
}

/// What a frame's poll of the result stream concluded.
#[derive(Debug)]
pub enum PendingPoll {
    /// No result yet — keep the modal open, submit disabled.
    Pending,
    /// Every fired command succeeded — close the modal.
    Success,
    /// A command failed (server error message), a permission denial
    /// arrived, or the timeout elapsed — show the message inline and
    /// re-enable submit.
    Failed(String),
}

impl PendingCommands {
    /// Arm a watcher for a single command, snapshotting the current
    /// result seq from `state`.
    pub fn single(state: &State, command: &'static str) -> Self {
        Self::new(state, vec![command])
    }

    /// Arm a watcher for several commands fired together (they must
    /// all succeed for the submit to count as successful).
    pub fn new(state: &State, expect: Vec<&'static str>) -> Self {
        Self {
            expect,
            after_seq: state.command_result_seq,
            started: Instant::now(),
        }
    }

    /// Consume any new results and report where the submit stands.
    /// Call once per frame while the modal is open.
    pub fn poll(&mut self, state: &State) -> PendingPoll {
        let after = self.after_seq;
        for rec in state.command_results.iter().filter(|r| r.seq > after) {
            self.after_seq = rec.seq;
            match rec.command.as_deref() {
                // PermissionDenied carries no command name; with a
                // submit in flight it can only be ours (the modal
                // scrim blocks every other command surface).
                None => return PendingPoll::Failed(rec.message.clone()),
                Some(c) if self.expect.contains(&c) => {
                    if !rec.success {
                        return PendingPoll::Failed(rec.message.clone());
                    }
                    self.expect.retain(|e| *e != c);
                }
                // A result for some other command (e.g. a background
                // RequestRegisteredUsers refresh) — not ours.
                Some(_) => {}
            }
        }
        if self.expect.is_empty() {
            return PendingPoll::Success;
        }
        if self.started.elapsed() >= RESULT_TIMEOUT {
            return PendingPoll::Failed("Server didn't respond — check your connection and try again.".to_string());
        }
        PendingPoll::Pending
    }
}

/// The server-side command name a GUI-fired [`Command`] correlates
/// with (the `command` field of the `CommandResult` reply). Only the
/// commands that modal surfaces fire are mapped.
pub fn wire_name(cmd: &Command) -> Option<&'static str> {
    Some(match cmd {
        Command::RenameRoom { .. } => "RenameRoom",
        Command::SetRoomDescription { .. } => "SetRoomDescription",
        Command::SetRoomAcl { .. } => "SetRoomAcl",
        Command::MoveRoom { .. } => "MoveRoom",
        Command::KickUser { .. } => "KickUser",
        Command::BanUser { .. } => "BanUser",
        Command::Elevate { .. } => "Elevate",
        _ => return None,
    })
}
