use crate::sap::packets::{StandardRequest, StateKind};
use calloop::channel::Sender;
use sonamu_sync::EncapsulatedLock;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Client state the server reads, like a wl surface's committed state.
///
/// The client publishes a value (`StatePublisher`) and sends `Damage(kind)`;
/// the server reads it and sends back `DamageAck(kind)`.
#[derive(Clone)]
pub struct SharedState<T: Clone> {
    kind: StateKind,
    lock: EncapsulatedLock<T>,
    /// Published since `take_unread` last saw it: only then is a read acked (an ack wakes the client)
    unread: Arc<AtomicBool>,
}
impl<T: Clone> SharedState<T> {
    pub fn new(kind: StateKind, initial: T) -> Self {
        Self {
            kind,
            lock: EncapsulatedLock::new(initial),
            unread: Arc::default(),
        }
    }

    /// Whether a value was published since the last call: the caller acks it if so
    pub fn take_unread(&self) -> bool {
        self.unread.swap(false, Ordering::AcqRel)
    }

    pub const fn kind(&self) -> StateKind {
        self.kind
    }

    /// Server side; the caller sends the `DamageAck`
    pub fn get(&self) -> T {
        self.lock.get()
    }
}

/// Client side of a `SharedState`.
///
/// Renders lazily and keeps at most one unread publish,
/// so damage while waiting for an ack is merged into the next publish.
pub struct StatePublisher<T: Clone> {
    state: SharedState<T>,
    damaged: bool,
    awaiting_ack: bool,
}
impl<T: Clone> StatePublisher<T> {
    /// Starts damaged so the first value gets published
    pub const fn new(state: SharedState<T>) -> Self {
        Self {
            state,
            damaged: true,
            awaiting_ack: false,
        }
    }

    pub const fn damage(&mut self) {
        self.damaged = true;
    }

    /// Call on `DamageAck(kind)` for this state's kind
    pub const fn ack(&mut self) {
        self.awaiting_ack = false;
    }

    /// Publishes a new value if damaged and the last one was read.
    /// Call after each batch of events.
    pub fn flush<Request: From<StandardRequest>>(
        &mut self,
        render: impl FnOnce() -> T,
        request_sender: &Sender<Request>,
    ) {
        if self.damaged && !self.awaiting_ack {
            self.state.lock.set(render());
            self.published(request_sender);
        }
    }

    /// After the value is set, so a reader acking it read it
    fn published<Request: From<StandardRequest>>(&mut self, request_sender: &Sender<Request>) {
        self.state.unread.store(true, Ordering::Release);
        // the server may already be gone while shutting down
        let _ = request_sender.send(StandardRequest::Damage(self.state.kind).into());
        self.damaged = false;
        self.awaiting_ack = true;
    }
}
impl<T: Clone + PartialEq> StatePublisher<T> {
    /// Like `flush`, but a value equal to the last one isn't published: the server would redo its work
    /// (eg a redraw) for nothing (eg the bar's readings unchanged as shown)
    pub fn flush_changed<Request: From<StandardRequest>>(
        &mut self,
        render: impl FnOnce() -> T,
        request_sender: &Sender<Request>,
    ) {
        if self.damaged && !self.awaiting_ack {
            self.damaged = false;
            if self.state.lock.set_if_changed(render()) {
                self.published(request_sender);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `flush_changed` published (sent `Damage`)
    fn flushed(
        publisher: &mut StatePublisher<u32>,
        value: u32,
        requests: &calloop::channel::Channel<StandardRequest>,
        sender: &Sender<StandardRequest>,
    ) -> bool {
        publisher.flush_changed(|| value, sender);
        matches!(
            requests.try_recv(),
            Ok(StandardRequest::Damage(StateKind::Surface))
        )
    }

    #[test]
    fn equal_values_are_not_published() {
        let state = SharedState::new(StateKind::Surface, 0);
        let mut publisher = StatePublisher::new(state.clone());
        let (sender, requests) = calloop::channel::channel();
        assert!(flushed(&mut publisher, 1, &requests, &sender));
        assert_eq!(state.get(), 1);
        publisher.ack();

        publisher.damage();
        assert!(!flushed(&mut publisher, 1, &requests, &sender));
        // nothing awaits an ack, and the damage was taken
        assert!(!flushed(&mut publisher, 2, &requests, &sender));
        publisher.damage();
        assert!(flushed(&mut publisher, 2, &requests, &sender));
        assert_eq!(state.get(), 2);
    }

    #[test]
    fn changed_values_wait_for_the_ack() {
        let state = SharedState::new(StateKind::Surface, 0);
        let mut publisher = StatePublisher::new(state.clone());
        let (sender, requests) = calloop::channel::channel();
        assert!(flushed(&mut publisher, 1, &requests, &sender));
        publisher.damage();
        assert!(!flushed(&mut publisher, 2, &requests, &sender));
        assert_eq!(state.get(), 1);
        publisher.ack();
        assert!(flushed(&mut publisher, 2, &requests, &sender));
    }

    #[test]
    fn only_a_publish_is_unread() {
        let state = SharedState::new(StateKind::Surface, 0);
        let mut publisher = StatePublisher::new(state.clone());
        let (sender, requests) = calloop::channel::channel();
        assert!(!state.take_unread());
        assert!(flushed(&mut publisher, 1, &requests, &sender));
        assert!(state.take_unread());
        // read again: nothing new
        assert!(!state.take_unread());
        publisher.ack();
        // equal, so not published
        publisher.damage();
        assert!(!flushed(&mut publisher, 1, &requests, &sender));
        assert!(!state.take_unread());
    }
}
