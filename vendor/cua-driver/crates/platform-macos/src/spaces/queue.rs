//! Bounded FIFO wait queue for macOS `CGVirtualDisplay` Space slots.
//!
//! Up to `MAX_VIRTUAL_DISPLAYS` (4) virtual displays may be active concurrently.
//! When all slots are occupied by other sessions, incoming callers enqueue here
//! in strict FIFO order and automatically receive the next freed slot instead
//! of failing immediately with `Busy`. Waiters that time out or drop/cancel
//! clean up their entry via `WaiterGuard` and pass any already-issued handoff
//! to the next live waiter.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::oneshot;

use super::types::SpaceError;

pub const MAX_VIRTUAL_DISPLAYS: usize = 4;
pub const MAX_VIRTUAL_DISPLAY_WAITERS: usize = 32;
pub const DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT: Duration = Duration::from_secs(55);

enum Waker {
    Async(oneshot::Sender<()>),
    Sync(Arc<(Mutex<bool>, Condvar)>),
}

impl Waker {
    fn wake(self) -> bool {
        match self {
            Self::Async(tx) => tx.send(()).is_ok(),
            Self::Sync(pair) => {
                let (lock, cv) = &*pair;
                let mut ready = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *ready {
                    return false;
                }
                *ready = true;
                cv.notify_one();
                true
            }
        }
    }
}

struct Waiter {
    id: u64,
    waker: Waker,
}

#[derive(Default)]
struct WaitQueueState {
    next_id: u64,
    waiters: VecDeque<Waiter>,
    handed_off: HashSet<u64>,
}

fn wait_queue() -> &'static Mutex<WaitQueueState> {
    static QUEUE: OnceLock<Mutex<WaitQueueState>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(WaitQueueState::default()))
}

fn wake_next_locked(state: &mut WaitQueueState) {
    while let Some(waiter) = state.waiters.pop_front() {
        let id = waiter.id;
        if waiter.waker.wake() {
            state.handed_off.insert(id);
            return;
        }
    }
}

/// Notify the head of the FIFO wait queue that a virtual display slot was freed.
pub(super) fn notify_slot_freed() {
    let mut state = wait_queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    wake_next_locked(&mut state);
}

/// Attempt to claim a virtual display slot under strict FIFO ordering.
///
/// Unqueued callers (`waiter_id == None`) cannot cut ahead of queued waiters
/// or in-flight handoffs.
pub(super) fn try_claim_slot(active_count: usize, waiter_id: Option<u64>) -> bool {
    if active_count >= MAX_VIRTUAL_DISPLAYS {
        return false;
    }
    let mut state = wait_queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(id) = waiter_id {
        if state.handed_off.remove(&id) {
            return true;
        }
        if state.waiters.front().is_some_and(|w| w.id == id)
            && active_count + state.handed_off.len() < MAX_VIRTUAL_DISPLAYS
        {
            state.waiters.pop_front();
            return true;
        }
        return false;
    }
    state.waiters.is_empty() && active_count + state.handed_off.len() < MAX_VIRTUAL_DISPLAYS
}

/// Release a waiter that no longer needs a slot (e.g. reused its own display,
/// timed out, or was cancelled), forwarding any issued handoff to the next waiter.
pub(super) fn release_unused_waiter(waiter_id: Option<u64>) {
    let Some(id) = waiter_id else {
        return;
    };
    let mut state = wait_queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.waiters.retain(|w| w.id != id);
    if state.handed_off.remove(&id) {
        wake_next_locked(&mut state);
    }
}

/// RAII cancellation/cleanup guard for a queued virtual-display waiter.
pub(super) struct WaiterGuard {
    id: u64,
    armed: bool,
}

impl WaiterGuard {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        release_unused_waiter(Some(self.id));
    }
}

pub(super) fn enqueue_async() -> Result<(WaiterGuard, oneshot::Receiver<()>), SpaceError> {
    let mut state = wait_queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.waiters.len() >= MAX_VIRTUAL_DISPLAY_WAITERS {
        return Err(SpaceError::QueueFull {
            max_displays: MAX_VIRTUAL_DISPLAYS,
            max_waiters: MAX_VIRTUAL_DISPLAY_WAITERS,
        });
    }
    state.next_id = state.next_id.wrapping_add(1).max(1);
    let id = state.next_id;
    let (tx, rx) = oneshot::channel();
    state.waiters.push_back(Waiter {
        id,
        waker: Waker::Async(tx),
    });
    Ok((WaiterGuard { id, armed: true }, rx))
}

pub(super) fn enqueue_sync() -> Result<(WaiterGuard, Arc<(Mutex<bool>, Condvar)>), SpaceError> {
    let mut state = wait_queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.waiters.len() >= MAX_VIRTUAL_DISPLAY_WAITERS {
        return Err(SpaceError::QueueFull {
            max_displays: MAX_VIRTUAL_DISPLAYS,
            max_waiters: MAX_VIRTUAL_DISPLAY_WAITERS,
        });
    }
    state.next_id = state.next_id.wrapping_add(1).max(1);
    let id = state.next_id;
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    state.waiters.push_back(Waiter {
        id,
        waker: Waker::Sync(Arc::clone(&pair)),
    });
    Ok((WaiterGuard { id, armed: true }, pair))
}
