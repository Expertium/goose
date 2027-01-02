use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{oneshot, Notify};

use super::SessionLiveEvent;

/// Outcome of reading from a [`LiveEventReceiver`] without waiting.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TryRecvError {
    Empty,
    Disconnected,
}

#[allow(clippy::large_enum_variant)]
enum QueueEntry {
    Event(SessionLiveEvent),
    /// The receiver acknowledges a drain barrier once it handled every entry before it.
    Barrier(oneshot::Sender<()>),
}

struct QueueState {
    entries: VecDeque<QueueEntry>,
    senders: usize,
    receiver_alive: bool,
}

struct LiveEventQueue {
    capacity: usize,
    state: Mutex<QueueState>,
    notify: Notify,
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
                // Ordinary events are dropped when the queue is full so a stalled
                // connection cannot grow memory.
                return;
            }
            // Run state is never dropped: make room by discarding an older queued run
            // state, or the oldest event when there is none, so a connection that fell
            // behind still ends up on the latest busy/idle state.
            let removable = state
                .entries
                .iter()
                .position(|entry| {
                    matches!(entry, QueueEntry::Event(SessionLiveEvent::ActiveRun(_)))
                })
                .or_else(|| {
                    state
                        .entries
                        .iter()
                        .position(|entry| matches!(entry, QueueEntry::Event(_)))
                });
            if let Some(index) = removable {
                state.entries.remove(index);
            }
        }
        state.entries.push_back(QueueEntry::Event(event));
        drop(state);
        self.notify.notify_one();
    }

    async fn drain(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        {
            let mut state = self.lock();
            if !state.receiver_alive || state.senders == 0 {
                return;
            }
            state.entries.push_back(QueueEntry::Barrier(ack_tx));
        }
        self.notify.notify_one();
        let _ = ack_rx.await;
    }
}

/// Sending half of one connection's live-event queue. Clones feed the same queue; the
/// receiver sees the stream end when the last clone is dropped.
pub(crate) struct LiveEventSender {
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
    /// Queues the event without waiting. Ordinary events are dropped when the queue is
    /// full; run-state transitions are always kept.
    pub(crate) fn send(&self, event: SessionLiveEvent) {
        self.queue.push(event);
    }

    /// Waits until the receiver has handled every event queued so far, so an update sent
    /// directly to the connection afterwards cannot overtake a queued one.
    pub(crate) async fn drain(&self) {
        self.queue.drain().await;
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
        }
    }
}

/// Receiving half of one connection's live-event queue.
pub(crate) struct LiveEventReceiver {
    queue: Arc<LiveEventQueue>,
}

impl LiveEventReceiver {
    pub(crate) fn try_recv(&mut self) -> Result<SessionLiveEvent, TryRecvError> {
        let mut state = self.queue.lock();
        loop {
            match state.entries.pop_front() {
                Some(QueueEntry::Event(event)) => return Ok(event),
                Some(QueueEntry::Barrier(ack)) => {
                    let _ = ack.send(());
                }
                None => break,
            }
        }
        if state.senders == 0 {
            return Err(TryRecvError::Disconnected);
        }
        Err(TryRecvError::Empty)
    }

    pub(crate) async fn recv(&mut self) -> Option<SessionLiveEvent> {
        let queue = Arc::clone(&self.queue);
        loop {
            let notified = queue.notify.notified();
            tokio::pin!(notified);
            // Register interest before looking at the queue so a send that lands between
            // the check and the await is not missed.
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
    }
}

/// Creates a bounded live-event queue for one connection.
pub(crate) fn live_events_channel(capacity: usize) -> (LiveEventSender, LiveEventReceiver) {
    let queue = Arc::new(LiveEventQueue {
        capacity: capacity.max(1),
        state: Mutex::new(QueueState {
            entries: VecDeque::new(),
            senders: 1,
            receiver_alive: true,
        }),
        notify: Notify::new(),
    });
    (
        LiveEventSender {
            queue: Arc::clone(&queue),
        },
        LiveEventReceiver { queue },
    )
}
