use budget::*;

struct R; struct S; struct E;
impl Metered for R { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
impl Metered for S { type Kind = Effect; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }

fn send<T: Send>(_: &T) {}
fn send_sync_clone<T: Send + Sync + Clone>() {}
const P: Price = Price::lit("0.005");

// A Spend is shared and cloned by every organ; the futures of both verbs are Send, so a paid call
// can live inside any spawned task. Its switch is held by whoever decides the work is over, which
// is usually another task than the one paying.
async fn f(s: &Spend, k: ReservationId) {
    send_sync_clone::<Spend>();
    send_sync_clone::<Cancel>();
    let (_work, stop) = s.cancellable();
    stop.now();
    let a = s.pay(P, || async { Ok::<R, E>(R) });
    send(&a);
    let b = s.pay_once(k, P, || async { Ok::<S, E>(S) });
    send(&b);
    // A job started under the check can live in a spawned task like any other.
    let c = s.with_room(P, |_job| async { 1_u8 });
    send(&c);
    let _ = a.await;
    let _ = b.await;
    let _ = c.await;
}

fn main() {}
