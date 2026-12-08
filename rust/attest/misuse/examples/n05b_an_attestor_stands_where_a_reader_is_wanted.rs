// EXPECT: RUNTIME
// MISUSE: passing `&attestor` where a `&Reader` is expected works (an Attestor derefs to its Reader), and the same call site cannot write.
use misuse::*;
use rs_owner as owner;
fn is_current(row: Stored<bool>, who: &Reader<owner::Verdict, bool>, q: &owner::Verdict) -> bool { row.into_current(who, q).is_ok() }
fn main() {
    let l = owner::labeller();
    let q = owner::Verdict("x".into());
    let row = store(&l.record(&q, Answer::Given(true)).unwrap());
    if is_current(row, &l, &q) { runtime("an Attestor is accepted where a Reader is wanted"); } else { silent("design", "not current"); }
}
