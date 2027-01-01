//! The queue of commands waiting for an account's thread.

use om_ipc::{IpcCommand, IpcResponse};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;
use tokio::sync::oneshot;

/// Ordinary commands that may wait at once. More means something is wrong; refuse them.
const MAX_WAITING_COMMANDS: usize = 256;

/// One command and where to send its answer.
pub(super) struct Envelope {
    pub(super) request_id: String,
    pub(super) command: IpcCommand,
    pub(super) reply: oneshot::Sender<IpcResponse>,
    pub(super) received: Instant,
}

/// Private internal actor events posted only by trusted `om-core` off-actor workers
/// (never constructible over public IPC, `C2-4`, `C2-5`, `X2-6`).
pub(super) enum InternalAuditEvent {
    BackupCreated {
        path: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    SessionLoggedIn {
        user_id: Option<String>,
        session_state: String,
    },
    SessionLoggedOut,
}

/// Commands for one account. A Halt always goes first and is never refused for lack of room.
pub(super) struct Mailbox {
    lanes: Mutex<Lanes>,
    changed: Condvar,
}

#[derive(Default)]
struct Lanes {
    halts: VecDeque<Envelope>,
    internal: VecDeque<InternalAuditEvent>,
    commands: VecDeque<Envelope>,
    shutdown: bool,
    closed: bool,
}

pub(super) enum Next {
    Message(Box<Envelope>),
    Internal(InternalAuditEvent),
    Shutdown,
    DeadlineReached,
}

/// Why a command was not accepted. Nothing was done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refused {
    Full,
    Closed,
}

impl Mailbox {
    pub(super) fn new() -> Self {
        Self {
            lanes: Mutex::new(Lanes::default()),
            changed: Condvar::new(),
        }
    }

    fn lanes(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().expect("mailbox lock poisoned")
    }

    pub(super) fn post(&self, envelope: Envelope) -> Result<(), Refused> {
        let mut lanes = self.lanes();
        if lanes.closed {
            return Err(Refused::Closed);
        }
        if matches!(envelope.command, IpcCommand::RiskHalt { .. }) {
            lanes.halts.push_back(envelope);
        } else if lanes.commands.len() < MAX_WAITING_COMMANDS {
            lanes.commands.push_back(envelope);
        } else {
            return Err(Refused::Full);
        }
        drop(lanes);
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn post_internal(&self, event: InternalAuditEvent) -> Result<(), Refused> {
        let mut lanes = self.lanes();
        if lanes.closed {
            return Err(Refused::Closed);
        }
        lanes.internal.push_back(event);
        drop(lanes);
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn request_shutdown(&self) {
        self.lanes().shutdown = true;
        self.changed.notify_one();
    }

    /// Whether a Halt is waiting. Long work on the account's thread asks this between steps.
    pub(super) fn halt_waiting(&self) -> bool {
        !self.lanes().halts.is_empty()
    }

    /// Waits for the next message: Halts, then shutdown, then internal audit events, then commands.
    pub(super) fn next(&self, deadline: Instant) -> Next {
        let mut lanes = self.lanes();
        loop {
            if let Some(halt) = lanes.halts.pop_front() {
                return Next::Message(Box::new(halt));
            }
            if lanes.shutdown {
                return Next::Shutdown;
            }
            if let Some(event) = lanes.internal.pop_front() {
                return Next::Internal(event);
            }
            if let Some(command) = lanes.commands.pop_front() {
                return Next::Message(Box::new(command));
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return Next::DeadlineReached;
            }
            lanes = self
                .changed
                .wait_timeout(lanes, wait)
                .expect("mailbox lock poisoned")
                .0;
        }
    }

    fn close(&self) {
        let waiting = {
            let mut lanes = self.lanes();
            lanes.closed = true;
            (
                std::mem::take(&mut lanes.halts),
                std::mem::take(&mut lanes.internal),
                std::mem::take(&mut lanes.commands),
            )
        };
        // Dropping an envelope tells its sender that no answer will come.
        drop(waiting);
    }
}

/// Closes the mailbox when the account's thread ends, even by a panic, so callers get an error
/// instead of waiting for an answer that cannot come.
pub(super) struct CloseOnExit(pub(super) Arc<Mailbox>);

impl Drop for CloseOnExit {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_domain::TradingMode;
    use std::time::Duration;

    fn envelope(command: IpcCommand) -> (Envelope, oneshot::Receiver<IpcResponse>) {
        let (reply, answer) = oneshot::channel();
        let envelope = Envelope {
            request_id: "r".into(),
            command,
            reply,
            received: Instant::now(),
        };
        (envelope, answer)
    }

    fn halt() -> IpcCommand {
        IpcCommand::RiskHalt {
            account_id: "A".into(),
            mode: TradingMode::Paper,
            note: None,
        }
    }

    #[test]
    fn halt_overtakes_a_full_queue_and_a_shutdown() {
        let mailbox = Mailbox::new();
        for _ in 0..MAX_WAITING_COMMANDS {
            assert!(mailbox.post(envelope(IpcCommand::Ping).0).is_ok());
        }
        assert_eq!(
            mailbox.post(envelope(IpcCommand::Ping).0),
            Err(Refused::Full)
        );
        mailbox.request_shutdown();
        assert!(!mailbox.halt_waiting());
        assert!(mailbox.post(envelope(halt()).0).is_ok());
        assert!(mailbox.halt_waiting());

        let Next::Message(first) = mailbox.next(Instant::now()) else {
            panic!("expected a message");
        };
        assert_eq!(first.command, halt());
        assert!(matches!(mailbox.next(Instant::now()), Next::Shutdown));
    }

    #[test]
    fn senders_are_told_when_the_thread_ends() {
        let mailbox = Arc::new(Mailbox::new());
        let (waiting, mut answer) = envelope(IpcCommand::Ping);
        mailbox.post(waiting).unwrap();
        drop(CloseOnExit(Arc::clone(&mailbox)));
        assert!(answer
            .try_recv()
            .is_err_and(|e| e == oneshot::error::TryRecvError::Closed));
        assert_eq!(mailbox.post(envelope(halt()).0), Err(Refused::Closed));
    }

    #[test]
    fn a_quiet_mailbox_returns_at_the_deadline() {
        let started = Instant::now();
        let next = Mailbox::new().next(started + Duration::from_millis(20));
        assert!(matches!(next, Next::DeadlineReached));
        assert!(started.elapsed() >= Duration::from_millis(20));
    }
}
