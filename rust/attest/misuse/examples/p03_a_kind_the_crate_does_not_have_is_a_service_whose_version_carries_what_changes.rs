// EXPECT: RUNTIME
// MISUSE: (weight audit pressure test.) The crate keeps no kind list and has no door for a kind of its own (R1 stays unbuilt until a
//   caller needs one). A classifier that is not a model has to be written as a `service`. The trap is a classifier whose weights
//   change under a constant version string: nothing here can see that, the same promise as a function body. What this pins is the
//   one thing the caller CAN do: put a digest of the weights in `version`, and a new set of weights is then a changed attestor.
use misuse::*;
fn main() {
    let w = Word::new("w");
    let v1 = Attestor::<Word, u64>::service(crate_name!(), "toxicity-classifier", "weights-sha256:aaaa").unwrap();
    let v2 = Attestor::<Word, u64>::service(crate_name!(), "toxicity-classifier", "weights-sha256:bbbb").unwrap();
    let row = store(&v1.record(&w, Answer::Given(1)).unwrap());
    let same_role = v1.identity().role() == v2.identity().role();
    match row.into_current(&v2, &w) {
        Err(Rejection::AttestorChanged(_)) if same_role => runtime("new weights under one role: AttestorChanged, same role (so early cutoff still applies downstream)"),
        _ => silent("wrong-answer", "new weights were not a changed attestor, or became a new role"),
    }
}
