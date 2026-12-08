// EXPECT: RUNTIME
// MISUSE: (was: a hand-written parent forgetting the child's basis) Nesting carries the basis.
use misuse::*;
#[derive(Question)] #[question(kind = "m.inner.v1", output = ())] struct Inner { label: String, #[question(upstream, about = Word("x".into()))] up: Attestation<Word, u64>, #[question(state)] t: Versioned<()> }
#[derive(Question)] #[question(kind = "m.outer.v1", output = bool)] struct Outer { inner: Inner }
fn main() {
    let up = len("1").ask(&Word::new("x")).unwrap();
    let o: Attestor<Outer, bool> = Attestor::service(crate_name!(), "o", "1").unwrap();
    let a = o.record(&Outer { inner: Inner { label: "i".into(), up: up.clone(), t: Versioned::new("t", "1", ()).unwrap() } }, Answer::Given(true)).unwrap();
    if a.basis().upstreams().len() == 1 && a.basis().states().len() == 1 { runtime("basis carried"); } else { silent("wrong-answer", "basis dropped"); }
}
