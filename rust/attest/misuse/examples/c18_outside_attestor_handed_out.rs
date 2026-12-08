// EXPECT: SILENT spoof
// MISUSE: a holder of a `&Attestor<_, _>` says whatever it likes in its name. ACCEPTED, documented: keep it private
//   to the code that really obtains the answer, and give checking code a Reader (r01).
use misuse::*;
use rs_owner as owner;
fn shared() -> Attestor<owner::Verdict, bool> { owner::labeller() }
fn main() {
    let a = shared().record(&owner::Verdict("x".into()), Answer::Given(true)).unwrap();
    silent("spoof", &format!("answer={:?} accepted as the labeller's", a.answer()));
}
