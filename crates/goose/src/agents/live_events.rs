use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

use super::SessionLiveEvent;

/// Outcome of reading from a [`LiveEventReceiver`] without waiting.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TryRecvError {
    Empty,
    Disconnected,
}

struct QueueState {
    events: VecDeque<SessionLiveEvent>,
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
        if state.events.len() >= self.capacity {
            if !matches!(event, SessionLiveEvent::ActiveRun(_)) {
                // Ordinary events are dropped when the queue is full so a stalled
                // connection cannot grow memory.
                return;
            }
            // Run state is never dropped: make room by discarding an older queued run
            // state, or the oldest event when there is none, so a connection that fell
            // behind still ends up on the latest busy/idle state.
            let queued_run_state = state
                .events
                .iter()
                .position(|queued| matches!(queued, SessionLiveEvent::ActiveRun(_)));
            match queued_run_state {
                Some(index) => {
                    state.events.remove(index);
                }
                None => {
                    state.events.pop_front();
                }
            }
        }
        state.events.push_back(event);
        drop(state);
        self.notify.notify_one();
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
        if let Some(event) = state.events.pop_front() {
            return Ok(event);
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
        state.events.clear();
    }
}

/// Creates a bounded live-event queue for one connection.
pub(crate) fn live_events_channel(capacity: usize) -> (LiveEventSender, LiveEventReceiver) {
    let queue = Arc::new(LiveEventQueue {
        capacity: capacity.max(1),
        state: Mutex::new(QueueState {
            events: VecDeque::new(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::Message;

    fn message(text: &str) -> SessionLiveEvent {
        SessionLiveEvent::Message(Arc::new(Message::assistant().with_text(text)))
    }

    #[test]
    fn ordinary_events_are_dropped_when_the_queue_is_full() {
        let (tx, mut rx) = live_events_channel(2);
        tx.send(message("one"));
        tx.send(message("two"));
        tx.send(message("three"));

        assert!(matches!(rx.try_recv(), Ok(SessionLiveEvent::Message(_))));
        assert!(matches!(rx.try_recv(), Ok(SessionLiveEvent::Message(_))));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn run_state_is_kept_when_it_overflows_the_queue() {
        let (tx, mut rx) = live_events_channel(2);
        tx.send(message("one"));
        tx.send(message("two"));
        tx.send(SessionLiveEvent::ActiveRun(Some("run-1".into())));
        tx.send(message("three"));
        tx.send(SessionLiveEvent::ActiveRun(None));

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], SessionLiveEvent::Message(_)));
        assert!(matches!(events[1], SessionLiveEvent::ActiveRun(None)));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn run_state_is_delivered_in_order_when_there_is_room() {
        let (tx, mut rx) = live_events_channel(8);
        tx.send(SessionLiveEvent::ActiveRun(Some("run-1".into())));
        tx.send(message("hi"));
        tx.send(SessionLiveEvent::ActiveRun(None));

        assert!(matches!(
            rx.try_recv(),
            Ok(SessionLiveEvent::ActiveRun(Some(_)))
        ));
        assert!(matches!(rx.try_recv(), Ok(SessionLiveEvent::Message(_))));
        assert!(matches!(
            rx.try_recv(),
            Ok(SessionLiveEvent::ActiveRun(None))
        ));
    }

    #[tokio::test]
    async fn recv_ends_when_the_last_sender_is_dropped() {
        let (tx, mut rx) = live_events_channel(4);
        tx.send(message("bye"));
        drop(tx);

        assert!(matches!(
            rx.recv().await,
            Some(SessionLiveEvent::Message(_))
        ));
        assert!(rx.recv().await.is_none());
    }
}
