//! A synchronous gate for paid AI call starts: open (default), paused, or closed.
//!
//! [`CallStarts::pay`] is the sole entry point for discovery-vendor calls: it gates entry, then
//! delegates to [`budget::Spend::pay`]. Already-admitted calls always finish, regardless of
//! subsequent [`pause`](CallStarts::pause) or [`close`](CallStarts::close). `close` is permanent;
//! `pay` on a closed gate returns `Stopped::Cancelled` without ever polling the call closure.

use std::future::Future;
use std::task::Poll;
use budget::{Billed, Hold, PayError, Spend, Stopped};
use tokio::sync::watch;

/// A gate that lets AI-call starts through, holds them while paused, and cancels them when closed.
/// Default is open. Cheap clone: `watch::Sender` is `Clone`.
#[derive(Clone)]
pub struct CallStarts(watch::Sender<Kind>);

impl Default for CallStarts {
    fn default() -> Self {
        Self(watch::channel(Kind::Open).0)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Open,
    Paused,
    Closed,
}

impl CallStarts {
    /// Prevents new calls from starting. Idempotent; already-admitted calls run to completion.
    pub fn pause(&self) {
        self.0.send_if_modified(|k| {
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
        self.0.send_if_modified(|k| {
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
        self.0.send_if_modified(|k| {
            if *k != Kind::Closed {
                *k = Kind::Closed;
                true
            } else {
                false
            }
        });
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

    /// Waits until open (or closed), first-polls `future` synchronously under the gate's read
    /// lock, then releases the lock and lets the future run freely. Returns `None` if the gate is
    /// closed before the first poll. Never holds the gate lock across an await.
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
        let mut rx = self.0.subscribe();

        loop {
            // Phase 1: check gate state and optionally first-poll, all synchronously.
            // borrow_and_update marks the current value as seen so changed().await waits for
            // the NEXT change, not the value already observed.
            let step = std::future::poll_fn(|cx| {
                if cancel.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Step::Closed);
                }
                let borrow = rx.borrow_and_update();
                Poll::Ready(match *borrow {
                    Kind::Closed => Step::Closed,
                    Kind::Open => Step::FirstPoll(future.as_mut().poll(cx)),
                    Kind::Paused => Step::Wait,
                })
            })
            .await;

            match step {
                Step::Closed => return None,
                // Future completed on its first poll.
                Step::FirstPoll(Poll::Ready(v)) => return Some(v),
                // Admitted: future is pending. Run freely to completion regardless of later
                // pause or close (in-flight cancellation is handled inside the paid closure so
                // receipts are never dropped).
                Step::FirstPoll(Poll::Pending) => return Some(future.await),
                // Gate is paused: wait for the next state change or cancellation, then re-check.
                Step::Wait => {
                    let mut changed = std::pin::pin!(rx.changed());
                    let keep_going = std::future::poll_fn(|cx| {
                        if cancel.as_mut().poll(cx).is_ready() {
                            return Poll::Ready(false);
                        }
                        match changed.as_mut().poll(cx) {
                            Poll::Ready(Ok(())) => Poll::Ready(true),
                            Poll::Ready(Err(_)) => Poll::Ready(false),
                            Poll::Pending => Poll::Pending,
                        }
                    })
                    .await;
                    if !keep_going {
                        return None;
                    }
                }
            }
        }
    }
}

enum Step<T> {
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
}
