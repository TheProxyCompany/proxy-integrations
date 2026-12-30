//! Only the dedicated worker enters a potentially stalled privacy check. A
//! timeout releases callers, never the worker's slot. Queries own their
//! connections after open and do not run under this deadline.
use super::MessagesError;
use std::sync::{mpsc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) static STORE: OpenGate = OpenGate::new();
pub(crate) static CONTACTS: OpenGate = OpenGate::new();
const TIMEOUT: Duration = Duration::from_secs(3);
const COOLDOWN: Duration = Duration::from_secs(10);

enum State {
    Ready,
    Reading(Instant),
    Cooling(Instant),
}

pub(crate) struct OpenGate {
    state: Mutex<State>,
    changed: Condvar,
}

impl OpenGate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State::Ready),
            changed: Condvar::new(),
        }
    }

    pub(crate) fn run<T: Send + 'static>(
        &'static self,
        read: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, MessagesError> {
        let deadline = Instant::now() + TIMEOUT;
        let mut state = self.state.lock().unwrap();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(MessagesError::StoreTimedOut);
            }
            match *state {
                State::Reading(end) if end > now => {
                    state = self
                        .changed
                        .wait_timeout(state, end.min(deadline) - now)
                        .unwrap()
                        .0;
                }
                State::Ready => break,
                State::Cooling(end) if now >= end => break,
                _ => return Err(MessagesError::StoreTimedOut),
            }
        }
        let (tx, rx) = mpsc::channel();
        *state = State::Reading(deadline);
        let worker = std::thread::Builder::new()
            .name("messages-access".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
                let mut state = self.state.lock().unwrap();
                let now = Instant::now();
                *state = if now >= deadline || result.is_err() {
                    State::Cooling(now + COOLDOWN)
                } else {
                    State::Ready
                };
                self.changed.notify_all();
                drop(state);
                if now < deadline {
                    let _ = tx.send(result);
                }
            });
        if let Err(error) = worker {
            *state = State::Ready;
            self.changed.notify_all();
            return Err(MessagesError::Worker(error));
        }
        drop(state);
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => Err(MessagesError::StoreTimedOut),
        }
    }
}
