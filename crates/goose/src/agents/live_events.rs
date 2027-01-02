use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

use super::SessionLiveEvent;

#[derive(Debug, PartialEq, Eq)]
pub enum TryRecvError {
    Empty,
    Disconnected,
}

struct QueueState {
    entries: VecDeque<SessionLiveEvent>,
    pushed: u64,
    removed: u64,
    senders: usize,
    receiver_alive: bool,
}

struct LiveEventQueue {
    capacity: usize,
    state: Mutex<QueueState>,
    notify: Notify,
    consumed: Notify,
}

impl LiveEventQueue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, event: SessionLiveEvent) {
        let mut state = self.lock();
        if !state.receiver_alive {
            return;
        }
        if state.entries.len() >= self.capacity {
            if !matches!(event, SessionLiveEvent::ActiveRun(_)) {
                return;
            }
            // Run state is never dropped: discard an older run state or the oldest event.
            let removable = state
                .entries
                .iter()
                .position(|queued| matches!(queued, SessionLiveEvent::ActiveRun(_)))
                .unwrap_or(0);
            state.entries.remove(removable);
        }
        state.entries.push_back(event);
        state.pushed += 1;
        drop(state);
        self.notify.notify_one();
    }

    async fn drain(&self) {
        let target = self.lock().pushed;
        loop {
            let notified = self.consumed.notified();
            tokio::pin!(notified);
            // Register interest before checking the queue so a pop in between is not missed.
            notified.as_mut().enable();
            if self.lock().removed >= target {
                return;
            }
            notified.await;
        }
    }
}

pub struct LiveEventSender {
    queue: Arc<LiveEventQueue>,
}

impl Clone for LiveEventSender {
    fn clone(&self) -> Self {
        self.queue.lock().senders += 1;
        Self {
            queue: Arc::clone(&self.queue),
        }
    }
}

impl LiveEventSender {
    /// Queues the event without waiting; ordinary events are dropped when the queue is full.
    pub fn send(&self, event: SessionLiveEvent) {
        self.queue.push(event);
    }

    /// Waits until the receiver handled every queued event, so a later direct update cannot overtake it.
    pub async fn drain(&self) {
        self.queue.drain().await;
    }

    /// Drops everything still queued, so stale events cannot arrive after a newer direct update.
    pub(crate) fn discard_queued_events(&self) {
        let mut state = self.queue.lock();
        state.entries.clear();
        state.removed = state.pushed;
        drop(state);
        self.queue.consumed.notify_waiters();
    }
}

impl Drop for LiveEventSender {
    fn drop(&mut self) {
        let last = {
            let mut state = self.queue.lock();
            state.senders -= 1;
            state.senders == 0
        };
        if last {
            self.queue.notify.notify_waiters();
            self.queue.consumed.notify_waiters();
        }
    }
}

pub struct LiveEventReceiver {
    queue: Arc<LiveEventQueue>,
}

impl LiveEventReceiver {
    pub fn try_recv(&mut self) -> Result<SessionLiveEvent, TryRecvError> {
        let mut state = self.queue.lock();
        let Some(event) = state.entries.pop_front() else {
            return if state.senders == 0 {
                Err(TryRecvError::Disconnected)
            } else {
                Err(TryRecvError::Empty)
            };
        };
        state.removed += 1;
        drop(state);
        self.queue.consumed.notify_waiters();
        Ok(event)
    }

    pub async fn recv(&mut self) -> Option<SessionLiveEvent> {
        let queue = Arc::clone(&self.queue);
        loop {
            let notified = queue.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_recv() {
                Ok(event) => return Some(event),
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => notified.await,
            }
        }
    }
}

impl Drop for LiveEventReceiver {
    fn drop(&mut self) {
        let mut state = self.queue.lock();
        state.receiver_alive = false;
        state.entries.clear();
        state.removed = state.pushed;
        drop(state);
        self.queue.consumed.notify_waiters();
    }
}

pub fn live_events_channel(capacity: usize) -> (LiveEventSender, LiveEventReceiver) {
    let queue = Arc::new(LiveEventQueue {
        capacity: capacity.max(1),
        state: Mutex::new(QueueState {
            entries: VecDeque::new(),
            pushed: 0,
            removed: 0,
            senders: 1,
            receiver_alive: true,
        }),
        notify: Notify::new(),
        consumed: Notify::new(),
    });
    (
        LiveEventSender {
            queue: Arc::clone(&queue),
        },
        LiveEventReceiver { queue },
    )
}
