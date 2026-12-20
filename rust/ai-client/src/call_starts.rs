//! A synchronous gate for paid AI call starts: open (default), paused, or closed.
//!
//! [`CallStarts::pay`] is the sole entry point for discovery-vendor calls: it gates entry, then
//! delegates to [`budget::Spend::pay`]. Already-admitted calls always finish, regardless of
//! subsequent [`pause`](CallStarts::pause) or [`close`](CallStarts::close). `close` is permanent;
//! `pay` on a closed gate returns `Stopped::Cancelled` without ever polling the call closure.
//!
//! Use [`CallStarts::child`] to derive a scoped gate (e.g., per-call revalidation) that inherits
//! its parent's `pause` and `close` atomically on every admission without affecting siblings.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use budget::{Billed, Hold, PayError, Spend, Stopped};
use tokio::sync::watch;

/// A gate that lets AI-call starts through, holds them while paused, and cancels them when closed.
/// Default is open. Cheap clone: `watch::Sender` and `Arc` are both cheap clones.
#[derive(Clone)]
pub struct CallStarts {
    tx: watch::Sender<Kind>,
    parent: Option<Arc<CallStarts>>,
}

impl Default for CallStarts {
    fn default() -> Self {
        Self {
            tx: watch::channel(Kind::Open).0,
            parent: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Open,
    Paused,
    Closed,
}

impl CallStarts {
    /// Creates a child gate scoped under `self`. Every admission through the child enforces BOTH
    /// `self` (and any ancestors) and the child gate atomically: if any ancestor is paused, the
    /// child waits; if any ancestor is closed, the child is closed. Pausing or closing the child
    /// never affects `self`.
    pub fn child(&self) -> CallStarts {
        CallStarts {
            tx: watch::channel(Kind::Open).0,
            parent: Some(Arc::new(self.clone())),
        }
    }

    /// Prevents new calls from starting. Idempotent; already-admitted calls run to completion.
    pub fn pause(&self) {
        self.tx.send_if_modified(|k| {
            if *k == Kind::Open {
                *k = Kind::Paused;
                true
            } else {
                false
            }
        });
    }

    /// Lets paused calls through. Idempotent.
    pub fn resume(&self) {
        self.tx.send_if_modified(|k| {
            if *k == Kind::Paused {
                *k = Kind::Open;
                true
            } else {
                false
            }
        });
    }

    /// Permanently closes the gate. All pending and future calls return `Stopped::Cancelled`.
    pub fn close(&self) {
        self.tx.send_if_modified(|k| {
            if *k != Kind::Closed {
                *k = Kind::Closed;
                true
            } else {
                false
            }
        });
    }

    /// Resolves immediately if this gate or any ancestor is already closed, or as soon as any of
    /// them calls [`CallStarts::close`]. Never resolves on `pause` or `resume`. Cancel-safe for
    /// use inside `tokio::select!`.
    pub async fn closed(&self) {
        let mut rxs = self.subscribe_chain();
        loop {
            for rx in &mut rxs {
                if *rx.borrow_and_update() == Kind::Closed {
                    return;
                }
            }
            if !wait_any_changed(&mut rxs, std::future::pending()).await {
                return;
            }
        }
    }

    /// Gates entry, then pays through [`Spend::pay`]. Returns `Stopped::Cancelled` if the gate is
    /// closed before the first poll of the pay future, or if `spend` is cancelled before admission.
    /// Bounds identical to `Spend::pay`.
    pub async fn pay<T, E, F, Fut>(
        &self,
        spend: &Spend,
        price: impl Into<Hold>,
        call: F,
    ) -> Result<Billed<T>, PayError<E>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: budget::Metered<Kind = budget::Repeatable> + Send + 'static,
        E: budget::MeteredErr + Send + 'static,
    {
        // Closed or cancelled before first poll → no hold taken, no ledger row, Cancelled.
        match self.start_until(spend.pay(price, call), spend.cancelled()).await {
            None => Err(PayError::Stopped(Stopped::Cancelled)),
            Some(r) => r,
        }
    }

    /// Gates an arbitrary paid future (e.g. a route-owned OCR or audio reader) behind this start
    /// gate. Waits while paused, admits on first poll when open, and returns `None` without
    /// polling if closed before admission.
    pub async fn gate<F: Future>(&self, future: F) -> Option<F::Output> {
        self.start(future).await
    }

    fn subscribe_chain(&self) -> Vec<watch::Receiver<Kind>> {
        let mut rxs = Vec::new();
        let mut cur = Some(self);
        while let Some(gate) = cur {
            rxs.push(gate.tx.subscribe());
            cur = gate.parent.as_deref();
        }
        rxs
    }

    /// Waits until open (or closed), first-polls `future` synchronously while open, then lets the
    /// future run freely. Returns `None` if the gate (or any ancestor) is closed before the first
    /// poll. Never holds a lock across an await.
    async fn start<F: Future>(&self, future: F) -> Option<F::Output> {
        self.start_until(future, std::future::pending()).await
    }

    async fn start_until<F: Future, C: Future<Output = ()>>(
        &self,
        future: F,
        cancel: C,
    ) -> Option<F::Output> {
        let mut future = std::pin::pin!(future);
        let mut cancel = std::pin::pin!(cancel);
        let mut rxs = self.subscribe_chain();

        loop {
            // Phase 1: check every gate in the chain and optionally first-poll, all synchronously.
            // borrow_and_update marks every level's current value as seen so changed().await waits
            // for the NEXT change at any level.
            let step = std::future::poll_fn(|cx| {
                if cancel.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Step::Closed);
                }
                let mut any_paused = false;
                let mut any_closed = false;
                for rx in &mut rxs {
                    match *rx.borrow_and_update() {
                        Kind::Closed => any_closed = true,
                        Kind::Paused => any_paused = true,
                        Kind::Open => {}
                    }
                }
                if any_closed {
                    Poll::Ready(Step::Closed)
                } else if any_paused {
                    Poll::Ready(Step::Wait)
                } else if rxs.split_last().is_some_and(|(_, earlier)| {
                    earlier.iter().any(|rx| rx.has_changed().unwrap_or(true))
                }) {
                    // An earlier level changed while we were scanning ancestors; retry so we only
                    // admit when every level in the chain was simultaneously `Open`.
                    Poll::Ready(Step::Retry)
                } else {
                    Poll::Ready(Step::FirstPoll(future.as_mut().poll(cx)))
                }
            })
            .await;

            match step {
                Step::Retry => continue,
                Step::Closed => return None,
                // Future completed on its first poll.
                Step::FirstPoll(Poll::Ready(v)) => return Some(v),
                // Admitted: future is pending. Run freely to completion regardless of later
                // pause or close (in-flight cancellation is handled inside the paid closure so
                // receipts are never dropped).
                Step::FirstPoll(Poll::Pending) => return Some(future.await),
                // At least one gate in the chain is paused: wait for any change or cancellation.
                Step::Wait => {
                    if !wait_any_changed(&mut rxs, cancel.as_mut()).await {
                        return None;
                    }
                }
            }
        }
    }
}

/// Waits until any receiver in `rxs` observes a change (returns `true`) or `cancel` resolves /
/// a sender drops (returns `false`).
async fn wait_any_changed<C: Future<Output = ()>>(
    rxs: &mut [watch::Receiver<Kind>],
    cancel: C,
) -> bool {
    let mut cancel = std::pin::pin!(cancel);
    type ChangedFut<'a> =
        Pin<Box<dyn Future<Output = Result<(), watch::error::RecvError>> + Send + 'a>>;
    let mut futs: Vec<ChangedFut<'_>> =
        rxs.iter_mut().map(|rx| Box::pin(rx.changed()) as _).collect();
    std::future::poll_fn(|cx| {
        if cancel.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
        }
        for fut in &mut futs {
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => return Poll::Ready(true),
                Poll::Ready(Err(_)) => return Poll::Ready(false),
                Poll::Pending => {}
            }
        }
        Poll::Pending
    })
    .await
}

enum Step<T> {
    Retry,
    Wait,
    Closed,
    FirstPoll(Poll<T>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Waker};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn open_gate_admits_immediately() {
        let gate = CallStarts::default();
        assert_eq!(gate.start(async { 7u32 }).await, Some(7));
    }

    #[tokio::test]
    async fn closed_gate_never_polls_future() {
        let gate = CallStarts::default();
        gate.close();
        let did_poll = std::sync::Arc::new(AtomicBool::new(false));
        let flag = did_poll.clone();
        let result = gate
            .start(async move {
                flag.store(true, Ordering::Relaxed);
                42u32
            })
            .await;
        assert_eq!(result, None);
        assert!(!did_poll.load(Ordering::Relaxed), "future was polled on a closed gate");
    }

    // Poll the future once synchronously to prove it is Pending while paused (the gate actually
    // holds it), then resume and drive it to completion.
    #[tokio::test]
    async fn paused_gate_holds_then_resumes() {
        let gate = CallStarts::default();
        gate.pause();
        let mut fut = std::pin::pin!(gate.start(async { 42u32 }));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
            "paused gate must hold the future"
        );
        gate.resume();
        assert_eq!(fut.await, Some(42));
    }

    // Poll once to confirm the future is Pending (gate held it), then close: must return None
    // without ever polling the inner future.
    #[tokio::test]
    async fn close_while_paused_cancels_waiting() {
        let gate = CallStarts::default();
        gate.pause();
        let did_poll = std::sync::Arc::new(AtomicBool::new(false));
        let flag = did_poll.clone();
        let mut fut = std::pin::pin!(gate.start(async move {
            flag.store(true, Ordering::Relaxed);
            99u32
        }));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
            "paused gate must hold the future"
        );
        gate.close();
        assert_eq!(fut.await, None);
        assert!(!did_poll.load(Ordering::Relaxed), "future was polled after close");
    }

    // The oneshot latch proves the future was first-polled (admitted) before close fires: the
    // future sends on its first poll (synchronously, inside the poll_fn callback), so
    // admitted_rx.await cannot return until the task has been admitted past the gate. Only then do
    // we close, proving already-admitted calls run to completion.
    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn admitted_call_finishes_after_close() {
        let gate = CallStarts::default();
        let (admitted_tx, admitted_rx) = oneshot::channel::<()>();
        let (tx, rx) = oneshot::channel::<u32>();
        let gate2 = gate.clone();
        let handle = tokio::spawn(async move {
            gate2
                .start(async move {
                    // Runs on the first (synchronous) poll inside poll_fn.
                    assert!(admitted_tx.send(()).is_ok());
                    rx.await.unwrap()
                })
                .await
        });
        // Wait until the future inside start has been admitted (first-polled).
        admitted_rx.await.unwrap();
        gate.close();
        tx.send(99).unwrap();
        assert_eq!(handle.await.unwrap(), Some(99));
    }

    #[tokio::test]
    async fn child_inherits_parent_pause_and_close_without_affecting_parent() {
        let parent = CallStarts::default();
        let child = parent.child();

        // Pausing the parent blocks the child even while the child is open.
        parent.pause();
        let mut fut = std::pin::pin!(child.gate(async { 11u32 }));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        parent.resume();
        assert_eq!(fut.await, Some(11));

        // Closing the child does not close the parent.
        child.close();
        assert_eq!(child.gate(async { 22u32 }).await, None);
        assert_eq!(parent.gate(async { 33u32 }).await, Some(33));

        // Closing the parent closes a fresh open child immediately.
        let sibling = parent.child();
        parent.close();
        assert_eq!(sibling.gate(async { 44u32 }).await, None);
    }

    #[tokio::test]
    async fn closed_ignores_pause_resume_and_resolves_on_self_or_parent_close() {
        let parent = CallStarts::default();
        let child = parent.child();
        let mut closed = std::pin::pin!(child.closed());
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // Pausing/resuming either gate must not resolve `closed()`.
        assert!(matches!(closed.as_mut().poll(&mut cx), Poll::Pending));
        parent.pause();
        assert!(matches!(closed.as_mut().poll(&mut cx), Poll::Pending));
        child.pause();
        assert!(matches!(closed.as_mut().poll(&mut cx), Poll::Pending));
        parent.resume();
        child.resume();
        assert!(matches!(closed.as_mut().poll(&mut cx), Poll::Pending));

        // Closing the parent resolves child.closed() immediately.
        parent.close();
        closed.await;

        // Already-closed gate resolves closed() immediately on entry.
        parent.closed().await;
        child.closed().await;
    }
}
