//! Bounded SPSC channels between SPDK threads.
//!
//! Payloads, credits, and close notifications use [`SpdkThread::try_spawn`].
//! Endpoint state is thread-confined in a registry stored in one TLS slot.
//! Channel code uses no `Arc`, locks, or atomics.
//!
//! Sending waits for a credit without blocking the reactor. Each received
//! message returns one credit, so the queue cannot exceed its capacity.
//! Dropping [`Sender`] lets the receiver drain queued messages before
//! [`Receiver::recv`] returns `None`. Dropping the receiver discards queued
//! messages and eventually fails sends with [`SendError`].
//!
//! # Shutdown
//!
//! Drop all channel endpoints and await [`done()`] before requesting the
//! current SPDK thread to exit. `done()` completes when all close handshakes
//! are complete and the thread has no channel state left. Do not create new
//! channels while waiting for it. Abrupt peer exit can leave state behind and
//! prevent `done()` from completing.
//!
//! ```no_run
//! use ironspdk::{spsc, SpdkThread};
//!
//! # fn example(worker: SpdkThread) {
//! let (mut tx, mut rx) = spsc::channel::<u64>(1024);
//! worker.spawn(move || async move {
//!     tx.send(42).await.expect("receiver alive");
//! });
//! SpdkThread::spawn_local(async move {
//!     while let Some(msg) = rx.recv().await {
//!         // handle msg
//!         # let _ = msg;
//!     }
//! });
//! # }
//! ```

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use crate::{OwnPtr, SPSC_TLS_SLOT, SpdkThread, TlsKey};

struct ChannelRegistry {
    states: HashMap<u64, Box<dyn Any>>,
    next_id: u64,
    done_wakers: Vec<Waker>,
}

impl ChannelRegistry {
    fn new() -> Self {
        Self {
            states: HashMap::new(),
            next_id: 1,
            done_wakers: Vec::new(),
        }
    }

    fn insert<S: 'static>(&mut self, state: S) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.states.insert(id, Box::new(state));
        id
    }

    fn remove(&mut self, id: u64) -> Vec<Waker> {
        self.states.remove(&id);
        if self.states.is_empty() {
            std::mem::take(&mut self.done_wakers)
        } else {
            Vec::new()
        }
    }

    fn with_state<S: 'static, R>(&mut self, id: u64, f: impl FnOnce(&mut S) -> R) -> R {
        let state = self
            .states
            .get_mut(&id)
            .and_then(|b| b.downcast_mut::<S>())
            .expect("spsc: channel state not found");
        f(state)
    }
}

static SPSC_TLS: TlsKey<RefCell<ChannelRegistry>> = TlsKey::new_reserved(SPSC_TLS_SLOT);

// Registry callbacks must not nest. Wake tasks and post messages after the
// borrow is released.
fn with_registry<R>(f: impl FnOnce(&mut ChannelRegistry) -> R) -> R {
    if SPSC_TLS.get().is_none() {
        SPSC_TLS.set(RefCell::new(ChannelRegistry::new()));
    }
    let registry = SPSC_TLS.get().expect("spsc registry must be initialized");
    f(&mut registry.borrow_mut())
}

fn insert_state<S: 'static>(state: S) -> u64 {
    with_registry(|r| r.insert(state))
}

fn remove_state(id: u64) {
    let wakers = with_registry(|r| r.remove(id));
    for waker in wakers {
        waker.wake();
    }
}

fn with_rx<T: 'static, R>(id: u64, f: impl FnOnce(&mut RxState<T>) -> R) -> R {
    with_registry(|r| r.with_state(id, f))
}

fn with_tx<R>(id: u64, f: impl FnOnce(&mut TxState) -> R) -> R {
    with_registry(|r| r.with_state(id, f))
}

#[derive(Clone)]
struct TxAddr {
    thread: SpdkThread,
    id: u64,
}

#[derive(Clone)]
struct RxAddr {
    thread: SpdkThread,
    id: u64,
}

struct TxState {
    // credits + in-flight payloads + queued payloads + in-flight credits
    // equals capacity.
    credits: usize,
    capacity: usize,
    rx: RxAddr,
    waker: Option<Waker>,
    rx_closed: bool,
    tx_closed_sent: bool,
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum Acquire {
    Send,
    Full,
    Closed,
}

impl TxState {
    fn try_acquire(&mut self) -> Acquire {
        if self.rx_closed {
            Acquire::Closed
        } else if self.credits > 0 {
            self.credits -= 1;
            Acquire::Send
        } else {
            Acquire::Full
        }
    }

    fn release_credit(&mut self) -> Option<Waker> {
        self.credits += 1;
        debug_assert!(self.credits <= self.capacity);
        self.waker.take()
    }

    fn on_rx_closed(&mut self) -> Option<Waker> {
        self.rx_closed = true;
        self.waker.take()
    }

    fn on_orphan(&mut self) -> Option<RxAddr> {
        if self.tx_closed_sent {
            return None;
        }
        self.tx_closed_sent = true;
        Some(self.rx.clone())
    }
}

struct RxState<T> {
    queue: VecDeque<T>,
    capacity: usize,
    waker: Option<Waker>,
    tx: Option<TxAddr>,
    closed: bool,
    tx_closed: bool,
    receiver_gone: bool,
    rx_closed_sent: bool,
}

enum PayloadOutcome {
    Queued(Option<Waker>),
    Dropped(Option<TxAddr>),
}

enum Dequeue<T> {
    Item(T),
    Empty,
    Disconnected,
}

enum TxClosedOutcome {
    Wake(Option<Waker>),
    Free(Option<TxAddr>),
}

enum ReceiverGoneOutcome {
    Free(Option<TxAddr>),
    Notify(Option<TxAddr>),
}

impl<T> RxState<T> {
    fn accept_payload(&mut self, tx_addr: TxAddr, msg: T) -> PayloadOutcome {
        self.tx = Some(tx_addr);
        if self.closed {
            PayloadOutcome::Dropped(self.ensure_rx_closed())
        } else {
            debug_assert!(self.queue.len() < self.capacity);
            self.queue.push_back(msg);
            PayloadOutcome::Queued(self.waker.take())
        }
    }

    fn ensure_rx_closed(&mut self) -> Option<TxAddr> {
        if self.rx_closed_sent {
            return None;
        }
        let tx = self.tx.clone()?;
        self.rx_closed_sent = true;
        Some(tx)
    }

    fn pop(&mut self) -> Dequeue<T> {
        if let Some(msg) = self.queue.pop_front() {
            Dequeue::Item(msg)
        } else if self.closed || self.tx_closed {
            Dequeue::Disconnected
        } else {
            Dequeue::Empty
        }
    }

    fn credit_target(&self) -> Option<TxAddr> {
        self.tx.clone()
    }

    fn on_tx_closed(&mut self, tx_addr: Option<TxAddr>) -> TxClosedOutcome {
        if let Some(addr) = tx_addr {
            self.tx = Some(addr);
        }
        self.tx_closed = true;
        if self.receiver_gone {
            TxClosedOutcome::Free(self.tx.clone())
        } else {
            TxClosedOutcome::Wake(self.waker.take())
        }
    }

    fn on_close(&mut self) -> Option<TxAddr> {
        self.closed = true;
        self.ensure_rx_closed()
    }

    fn on_receiver_gone(&mut self) -> ReceiverGoneOutcome {
        self.receiver_gone = true;
        self.closed = true;
        self.queue.clear();
        if self.tx_closed {
            ReceiverGoneOutcome::Free(self.tx.clone())
        } else {
            ReceiverGoneOutcome::Notify(self.ensure_rx_closed())
        }
    }
}

fn wake(waker: Option<Waker>) {
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn post<MakeFut, Fut>(dest: &SpdkThread, make: MakeFut)
where
    MakeFut: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
{
    if let Err(err) = dest.try_spawn(make)
        && !err.is_thread_exited()
    {
        panic!("spsc: failed to post control message: {}", err);
    }
}

fn deliver_payload<T: Send + 'static>(rx_id: u64, tx_addr: TxAddr, msg: T) {
    match with_rx(rx_id, |st: &mut RxState<T>| st.accept_payload(tx_addr, msg)) {
        PayloadOutcome::Queued(waker) => wake(waker),
        PayloadOutcome::Dropped(tx) => {
            if let Some(tx) = tx {
                deliver_rx_closed(&tx);
            }
        }
    }
}

fn post_payload<T: Send + 'static>(
    dest: &SpdkThread,
    rx_id: u64,
    tx_addr: TxAddr,
    msg: T,
) -> Result<(), T> {
    if dest.is_current() {
        deliver_payload(rx_id, tx_addr, msg);
        return Ok(());
    }

    let msg_ptr = OwnPtr::from_box(Box::new(msg));
    let tx = tx_addr.clone();
    let result = dest.try_spawn(move || {
        // SAFETY: the message owns the box until this single consumption.
        let msg = unsafe { msg_ptr.into_box() };
        deliver_payload(rx_id, tx, *msg);
        std::future::ready(())
    });

    match result {
        Ok(()) => Ok(()),
        Err(err) => {
            // SAFETY: posting failed, so the handler cannot consume the box.
            let msg = *unsafe { msg_ptr.into_box() };
            if err.is_thread_exited() {
                wake(with_tx(tx_addr.id, TxState::on_rx_closed));
                Err(msg)
            } else {
                panic!("spsc: failed to post payload: {}", err)
            }
        }
    }
}

fn deliver_rx_closed(tx: &TxAddr) {
    if tx.thread.is_current() {
        wake(with_tx(tx.id, TxState::on_rx_closed));
    } else {
        let tx_id = tx.id;
        post(&tx.thread, move || {
            wake(with_tx(tx_id, TxState::on_rx_closed));
            std::future::ready(())
        });
    }
}

fn deliver_credit(tx: &TxAddr) {
    if tx.thread.is_current() {
        wake(with_tx(tx.id, TxState::release_credit));
    } else {
        let tx_id = tx.id;
        post(&tx.thread, move || {
            wake(with_tx(tx_id, TxState::release_credit));
            std::future::ready(())
        });
    }
}

fn handle_tx_closed<T: Send + 'static>(rx_id: u64, tx_addr: Option<TxAddr>) {
    match with_rx(rx_id, |st: &mut RxState<T>| st.on_tx_closed(tx_addr)) {
        TxClosedOutcome::Wake(waker) => wake(waker),
        TxClosedOutcome::Free(tx) => {
            remove_state(rx_id);
            if let Some(tx) = tx {
                deliver_free_tx(&tx);
            }
        }
    }
}

fn deliver_tx_closed<T: Send + 'static>(dest: &SpdkThread, rx_id: u64, tx_addr: Option<TxAddr>) {
    if dest.is_current() {
        handle_tx_closed::<T>(rx_id, tx_addr);
    } else {
        post(dest, move || {
            handle_tx_closed::<T>(rx_id, tx_addr);
            std::future::ready(())
        });
    }
}

// FreeTx is the last sender-directed message for a channel. Credits and
// RxClosed precede it in FIFO order.
fn deliver_free_tx(tx: &TxAddr) {
    if tx.thread.is_current() {
        remove_state(tx.id);
    } else {
        let tx_id = tx.id;
        post(&tx.thread, move || {
            remove_state(tx_id);
            std::future::ready(())
        });
    }
}

fn orphan_tx<T: Send + 'static>(home: &TxAddr) {
    if let Some(rx) = with_tx(home.id, TxState::on_orphan) {
        deliver_tx_closed::<T>(&rx.thread, rx.id, Some(home.clone()));
    }
}

fn drop_receiver<T: Send + 'static>(rx_id: u64) {
    match with_rx(rx_id, |st: &mut RxState<T>| st.on_receiver_gone()) {
        ReceiverGoneOutcome::Free(tx) => {
            remove_state(rx_id);
            if let Some(tx) = tx {
                deliver_free_tx(&tx);
            }
        }
        ReceiverGoneOutcome::Notify(Some(tx)) => deliver_rx_closed(&tx),
        ReceiverGoneOutcome::Notify(None) => {}
    }
}

/// Error returned by [`Sender::send`]. Contains the unsent message.
#[derive(Debug, thiserror::Error)]
#[error("spsc channel is closed")]
pub struct SendError<T>(pub T);

impl<T> SendError<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

/// Error returned by [`Sender::try_send`]. Contains the unsent message.
#[derive(Debug, thiserror::Error)]
pub enum TrySendError<T> {
    #[error("spsc channel is full")]
    Full(T),
    #[error("spsc channel is closed")]
    Closed(T),
}

/// Error returned by [`Receiver::try_recv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TryRecvError {
    #[error("no message available")]
    Empty,
    #[error("spsc channel is disconnected")]
    Disconnected,
}

/// The sending half of an SPSC channel.
///
/// `Sender` is `Send`, but not `Sync` or `Clone`. Move it to the producer
/// thread before first use. First use binds it to that SPDK thread; later use
/// from another thread panics. Dropping it closes the sending side.
pub struct Sender<T: Send + 'static> {
    rx: RxAddr,
    capacity: usize,
    bound: RefCell<Option<TxAddr>>,
    _marker: PhantomData<T>,
}

impl<T: Send + 'static> Sender<T> {
    fn bind(&self) -> TxAddr {
        if let Some(home) = &*self.bound.borrow() {
            assert!(
                home.thread.is_current(),
                "spsc::Sender used from a non-home SPDK thread"
            );
            return home.clone();
        }
        let id = insert_state(TxState {
            credits: self.capacity,
            capacity: self.capacity,
            rx: self.rx.clone(),
            waker: None,
            rx_closed: false,
            tx_closed_sent: false,
        });
        let home = TxAddr {
            thread: SpdkThread::current(),
            id,
        };
        *self.bound.borrow_mut() = Some(home.clone());
        home
    }

    /// Sends a message, waiting for capacity when full.
    ///
    /// The future is cancel-safe. On closure it returns the message in
    /// [`SendError`].
    pub fn send(&mut self, msg: T) -> SendFut<'_, T> {
        SendFut {
            sender: self,
            msg: Some(msg),
            _marker: PhantomData,
        }
    }

    /// Sends a message without waiting for capacity.
    pub fn try_send(&mut self, msg: T) -> Result<(), TrySendError<T>> {
        let home = self.bind();
        match with_tx(home.id, TxState::try_acquire) {
            Acquire::Closed => Err(TrySendError::Closed(msg)),
            Acquire::Full => Err(TrySendError::Full(msg)),
            Acquire::Send => match post_payload(&self.rx.thread, self.rx.id, home, msg) {
                Ok(()) => Ok(()),
                Err(msg) => Err(TrySendError::Closed(msg)),
            },
        }
    }

    /// Returns whether the receiver is closed or its thread has exited.
    pub fn is_closed(&self) -> bool {
        if self.rx.thread.is_exited() {
            return true;
        }
        match &*self.bound.borrow() {
            None => false,
            Some(home) => {
                assert!(
                    home.thread.is_current(),
                    "spsc::Sender used from a non-home SPDK thread"
                );
                with_tx(home.id, |st| st.rx_closed)
            }
        }
    }
}

impl<T: Send + 'static> Drop for Sender<T> {
    fn drop(&mut self) {
        match self.bound.borrow().clone() {
            Some(home) if home.thread.is_current() => orphan_tx::<T>(&home),
            Some(home) => {
                let thread = home.thread.clone();
                post(&thread, move || {
                    orphan_tx::<T>(&home);
                    std::future::ready(())
                });
            }
            None => deliver_tx_closed::<T>(&self.rx.thread, self.rx.id, None),
        }
    }
}

impl<T: Send + 'static> std::fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sender")
            .field("rx_id", &self.rx.id)
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

/// Future returned by [`Sender::send`].
#[must_use]
pub struct SendFut<'a, T: Send + 'static> {
    sender: &'a mut Sender<T>,
    msg: Option<T>,
    _marker: PhantomData<Rc<()>>,
}

// The message is moved with Option::take, never projected out of a pin.
impl<T: Send + 'static> Unpin for SendFut<'_, T> {}

impl<T: Send + 'static> Future for SendFut<'_, T> {
    type Output = Result<(), SendError<T>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let msg = self
            .msg
            .take()
            .expect("spsc::SendFut polled after completion");
        let home = self.sender.bind();
        enum Act {
            Send,
            Park,
            Closed,
        }
        let act = with_tx(home.id, |st: &mut TxState| match st.try_acquire() {
            Acquire::Closed => Act::Closed,
            Acquire::Send => Act::Send,
            Acquire::Full => {
                st.waker = Some(cx.waker().clone());
                Act::Park
            }
        });
        match act {
            Act::Closed => Poll::Ready(Err(SendError(msg))),
            Act::Park => {
                self.msg = Some(msg);
                Poll::Pending
            }
            Act::Send => match post_payload(&self.sender.rx.thread, self.sender.rx.id, home, msg) {
                Ok(()) => Poll::Ready(Ok(())),
                Err(msg) => Poll::Ready(Err(SendError(msg))),
            },
        }
    }
}

impl<T: Send + 'static> Drop for SendFut<'_, T> {
    fn drop(&mut self) {
        if self.msg.is_none() {
            return;
        }
        if let Some(home) = self.sender.bound.borrow().clone() {
            assert!(home.thread.is_current());
            with_tx(home.id, |st| st.waker = None);
        }
    }
}

/// The receiving half of an SPSC channel.
///
/// The receiver is confined to the SPDK thread that called [`channel`].
pub struct Receiver<T: Send + 'static> {
    rx_id: u64,
    home: SpdkThread,
    _marker: PhantomData<(T, Rc<()>)>,
}

impl<T: Send + 'static> Receiver<T> {
    /// Receives the next message, or `None` once disconnected and drained.
    /// The future is cancel-safe.
    pub fn recv(&mut self) -> RecvFut<'_, T> {
        RecvFut { receiver: self }
    }

    /// Receives a queued message without waiting.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        assert!(
            self.home.is_current(),
            "spsc::Receiver must be used on its receiving SPDK thread"
        );
        match with_rx(self.rx_id, RxState::pop) {
            Dequeue::Item(msg) => {
                self.return_credit();
                Ok(msg)
            }
            Dequeue::Empty => Err(TryRecvError::Empty),
            Dequeue::Disconnected => Err(TryRecvError::Disconnected),
        }
    }

    /// Stops new sends. Queued messages remain receivable.
    ///
    /// The receiver state is released after the receiver is dropped and the
    /// sender closes its side.
    pub fn close(&mut self) {
        assert!(
            self.home.is_current(),
            "spsc::Receiver must be used on its receiving SPDK thread"
        );
        if let Some(tx) = with_rx(self.rx_id, RxState::<T>::on_close) {
            deliver_rx_closed(&tx);
        }
    }

    /// Returns whether the channel is disconnected.
    pub fn is_closed(&self) -> bool {
        assert!(
            self.home.is_current(),
            "spsc::Receiver must be used on its receiving SPDK thread"
        );
        with_rx(self.rx_id, |st: &mut RxState<T>| {
            st.closed || (st.tx_closed && st.queue.is_empty())
        })
    }

    fn return_credit(&self) {
        if let Some(tx) = with_rx(self.rx_id, |st: &mut RxState<T>| st.credit_target()) {
            deliver_credit(&tx);
        }
    }
}

impl<T: Send + 'static> Drop for Receiver<T> {
    fn drop(&mut self) {
        if self.home.is_current() {
            drop_receiver::<T>(self.rx_id);
        } else {
            let rx_id = self.rx_id;
            post(&self.home, move || {
                drop_receiver::<T>(rx_id);
                std::future::ready(())
            });
        }
    }
}

impl<T: Send + 'static> std::fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receiver")
            .field("rx_id", &self.rx_id)
            .finish_non_exhaustive()
    }
}

/// Future returned by [`Receiver::recv`].
#[must_use]
pub struct RecvFut<'a, T: Send + 'static> {
    receiver: &'a mut Receiver<T>,
}

impl<T: Send + 'static> Future for RecvFut<'_, T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(
            this.receiver.home.is_current(),
            "spsc::RecvFut must be polled on its receiving SPDK thread"
        );
        match with_rx(this.receiver.rx_id, |st| {
            let result = st.pop();
            if let Dequeue::Empty = result {
                st.waker = Some(cx.waker().clone());
            }
            result
        }) {
            Dequeue::Item(msg) => {
                this.receiver.return_credit();
                Poll::Ready(Some(msg))
            }
            Dequeue::Empty => Poll::Pending,
            Dequeue::Disconnected => Poll::Ready(None),
        }
    }
}

impl<T: Send + 'static> Drop for RecvFut<'_, T> {
    fn drop(&mut self) {
        if self.receiver.home.is_current() {
            with_rx(self.receiver.rx_id, |st: &mut RxState<T>| st.waker = None);
        }
    }
}

/// Future returned by [`done()`].
#[must_use]
pub struct DoneFut {
    home: SpdkThread,
    waker: Option<Waker>,
    _marker: PhantomData<Rc<()>>,
}

impl Future for DoneFut {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        assert!(self.home.is_current());
        let old_waker = self.waker.take();
        let result = with_registry(|registry| {
            if registry.states.is_empty() {
                return Poll::Ready(());
            }
            if let Some(old) = &old_waker {
                registry.done_wakers.retain(|w| !w.will_wake(old));
            }
            registry.done_wakers.push(cx.waker().clone());
            Poll::Pending
        });
        if result.is_pending() {
            self.waker = Some(cx.waker().clone());
        }
        result
    }
}

impl Drop for DoneFut {
    fn drop(&mut self) {
        let Some(waker) = self.waker.take() else {
            return;
        };
        if self.home.is_current() {
            with_registry(|registry| {
                registry.done_wakers.retain(|w| !w.will_wake(&waker));
            });
        }
    }
}

/// Waits until the current SPDK thread has no channel state left.
///
/// Drop all endpoints on this thread before awaiting. No new channels may be
/// created until the future completes. Call this before
/// [`SpdkThread::request_exit`].
pub fn done() -> DoneFut {
    DoneFut {
        home: SpdkThread::current(),
        waker: None,
        _marker: PhantomData,
    }
}

/// Creates a bounded SPSC channel on the current SPDK thread.
///
/// The receiver stays on this thread. Move the sender to the producer thread;
/// its first use binds it there. Capacity includes queued messages, messages
/// in transit, and received messages whose credit is still in transit.
///
/// # Panics
///
/// Panics if `capacity` is zero or called outside an SPDK thread.
pub fn channel<T: Send + 'static>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    assert!(capacity > 0, "spsc channel capacity must be at least 1");
    let home = SpdkThread::current();
    let rx_id = insert_state(RxState::<T> {
        queue: VecDeque::with_capacity(capacity),
        capacity,
        waker: None,
        tx: None,
        closed: false,
        tx_closed: false,
        receiver_gone: false,
        rx_closed_sent: false,
    });
    let rx = RxAddr {
        thread: home.clone(),
        id: rx_id,
    };
    (
        Sender {
            rx,
            capacity,
            bound: RefCell::new(None),
            _marker: PhantomData,
        },
        Receiver {
            rx_id,
            home,
            _marker: PhantomData,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::NonNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::task::Wake;

    struct CountWaker(Arc<AtomicUsize>);

    impl Wake for CountWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    fn count_waker() -> (Waker, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        (Waker::from(Arc::new(CountWaker(count.clone()))), count)
    }

    fn dummy_thread() -> SpdkThread {
        SpdkThread {
            raw: NonNull::dangling(),
        }
    }

    fn tx_addr(id: u64) -> TxAddr {
        TxAddr {
            thread: dummy_thread(),
            id,
        }
    }

    fn make_states(capacity: usize) -> (TxState, RxState<u32>) {
        (
            TxState {
                credits: capacity,
                capacity,
                rx: RxAddr {
                    thread: dummy_thread(),
                    id: 1,
                },
                waker: None,
                rx_closed: false,
                tx_closed_sent: false,
            },
            RxState {
                queue: VecDeque::with_capacity(capacity),
                capacity,
                waker: None,
                tx: None,
                closed: false,
                tx_closed: false,
                receiver_gone: false,
                rx_closed_sent: false,
            },
        )
    }

    fn assert_invariant(
        tx: &TxState,
        rx: &RxState<u32>,
        in_flight_payloads: usize,
        in_flight_credits: usize,
        capacity: usize,
    ) {
        assert_eq!(
            tx.credits + in_flight_payloads + rx.queue.len() + in_flight_credits,
            capacity
        );
    }

    #[test]
    fn credit_invariant() {
        const CAP: usize = 2;
        let (mut tx, mut rx) = make_states(CAP);
        let (send_waker, send_wakes) = count_waker();
        let (recv_waker, recv_wakes) = count_waker();
        let mut payloads = Vec::new();
        let mut credits = 0;

        for msg in 1..=CAP as u32 {
            assert_eq!(tx.try_acquire(), Acquire::Send);
            payloads.push(msg);
        }
        assert_eq!(tx.try_acquire(), Acquire::Full);
        tx.waker = Some(send_waker);

        let mut in_flight = payloads.len();
        for msg in payloads.drain(..) {
            in_flight -= 1;
            match rx.accept_payload(tx_addr(7), msg) {
                PayloadOutcome::Queued(None) => {}
                _ => panic!("payload not queued"),
            }
            assert_invariant(&tx, &rx, in_flight, credits, CAP);
        }
        for want in 1..=CAP as u32 {
            match rx.pop() {
                Dequeue::Item(got) => assert_eq!(got, want),
                _ => panic!("message missing"),
            }
            credits += 1;
            assert_invariant(&tx, &rx, 0, credits, CAP);
        }
        for _ in 0..CAP {
            credits -= 1;
            wake(tx.release_credit());
            assert_invariant(&tx, &rx, 0, credits, CAP);
        }
        assert_eq!(send_wakes.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(tx.credits, CAP);

        rx.waker = Some(recv_waker);
        assert_eq!(tx.try_acquire(), Acquire::Send);
        match rx.accept_payload(tx_addr(7), 42) {
            PayloadOutcome::Queued(waker) => wake(waker),
            _ => panic!("payload not queued"),
        }
        assert_eq!(recv_wakes.load(AtomicOrdering::SeqCst), 1);
        assert!(matches!(rx.pop(), Dequeue::Item(42)));
        assert!(tx.release_credit().is_none());
    }

    #[test]
    fn local_credit_invariant() {
        const CAP: usize = 2;
        let (mut tx, mut rx) = make_states(CAP);

        for msg in 0..32 {
            assert_eq!(tx.try_acquire(), Acquire::Send);
            match rx.accept_payload(tx_addr(7), msg) {
                PayloadOutcome::Queued(None) => {}
                _ => panic!("payload not queued"),
            }
            assert_invariant(&tx, &rx, 0, 0, CAP);
            assert!(matches!(rx.pop(), Dequeue::Item(got) if got == msg));
            assert!(tx.release_credit().is_none());
            assert_invariant(&tx, &rx, 0, 0, CAP);
        }
    }

    #[test]
    fn close_drops_late_payloads_once() {
        let (_tx, mut rx) = make_states(2);
        assert!(rx.on_close().is_none());
        assert!(!rx.rx_closed_sent);

        match rx.accept_payload(tx_addr(7), 1) {
            PayloadOutcome::Dropped(Some(addr)) => assert_eq!(addr.id, 7),
            _ => panic!("late payload not dropped"),
        }
        match rx.accept_payload(tx_addr(7), 2) {
            PayloadOutcome::Dropped(None) => {}
            _ => panic!("duplicate close notification"),
        }
        assert!(matches!(rx.pop(), Dequeue::Disconnected));
    }

    #[test]
    fn close_keeps_queued_messages() {
        let (_tx, mut rx) = make_states(2);
        match rx.accept_payload(tx_addr(7), 1) {
            PayloadOutcome::Queued(None) => {}
            _ => panic!("payload not queued"),
        }
        assert_eq!(rx.on_close().map(|addr| addr.id), Some(7));
        assert!(rx.on_close().is_none());
        assert!(matches!(rx.pop(), Dequeue::Item(1)));
        assert!(matches!(rx.pop(), Dequeue::Disconnected));
    }

    #[test]
    fn close_handshake_frees_state() {
        let (mut tx, mut rx) = make_states(2);
        match rx.accept_payload(tx_addr(7), 1) {
            PayloadOutcome::Queued(None) => {}
            _ => panic!("payload not queued"),
        }
        match rx.on_receiver_gone() {
            ReceiverGoneOutcome::Notify(Some(addr)) => assert_eq!(addr.id, 7),
            _ => panic!("sender not notified"),
        }
        match rx.accept_payload(tx_addr(7), 2) {
            PayloadOutcome::Dropped(None) => {}
            _ => panic!("late payload not dropped"),
        }
        match rx.on_tx_closed(None) {
            TxClosedOutcome::Free(Some(addr)) => assert_eq!(addr.id, 7),
            _ => panic!("sender state not freed"),
        }
        assert!(tx.on_orphan().is_some());
        assert!(tx.on_orphan().is_none());
    }

    #[test]
    fn close_wakes_parked_send() {
        let (mut tx, _rx) = make_states(1);
        let (waker, wakes) = count_waker();
        assert_eq!(tx.try_acquire(), Acquire::Send);
        assert_eq!(tx.try_acquire(), Acquire::Full);
        tx.waker = Some(waker);
        wake(tx.on_rx_closed());
        assert_eq!(wakes.load(AtomicOrdering::SeqCst), 1);
        assert!(tx.on_rx_closed().is_none());
        assert_eq!(tx.try_acquire(), Acquire::Closed);
    }

    #[test]
    fn last_state_wakes_done() {
        let mut registry = ChannelRegistry::new();
        let (waker, wakes) = count_waker();
        let id = registry.insert(1_u32);
        registry.done_wakers.push(waker);
        let wakers = registry.remove(id);
        assert_eq!(wakers.len(), 1);
        for waker in wakers {
            waker.wake();
        }
        assert_eq!(wakes.load(AtomicOrdering::SeqCst), 1);
        assert!(registry.states.is_empty());
    }
}
