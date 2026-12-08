// EXPECT: RUNTIME
// MISUSE: the gauntlet's p3_sds: two extractors vote, and extractor A is drawn again with another answer. As a composite the vote row rested on nothing and stayed current with the old
//   hazard codes. As a function over a question that rests on both answers it is BasisChanged; and a part that says the same thing again changes nothing (early cutoff).
use misuse::*;
use std::collections::BTreeSet;
#[derive(Question)] #[question(kind = "s.section.v1", output = BTreeSet<String>)] struct Section(String);
#[derive(Question)] #[question(kind = "s.vote.v1", output = BTreeSet<String>)]
struct Vote { section: Section, #[question(upstream, about = self.section)] a: Attestation<Section, BTreeSet<String>>, #[question(upstream, about = self.section)] b: Attestation<Section, BTreeSet<String>> }
fn vote(v: &Vote) -> Answer<BTreeSet<String>> {
    match (v.a.given(), v.b.given()) { (Some(x), Some(y)) => Answer::Given(x.intersection(y).cloned().collect()), _ => Answer::Declined { detail: "a part did not answer".into() } }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let codes = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
    let s = || Section("s2".into());
    let (ex_a, ex_b): (Attestor<Section, BTreeSet<String>>, Attestor<Section, BTreeSet<String>>) = (Attestor::service(crate_name!(), "ex-a", "1")?, Attestor::service(crate_name!(), "ex-b", "1")?);
    let f = Function::new(crate_name!(), "hazard-vote", "agree-1", vote)?;
    let (a1, b1) = (ex_a.record(&s(), Answer::Given(codes(&["H225", "H319", "H336"])))?, ex_b.record(&s(), Answer::Given(codes(&["H225", "H319", "H336"])))?);
    let row: Stored<BTreeSet<String>> = serde_json::from_str(&serde_json::to_string(&f.ask(&Vote { section: s(), a: a1.clone(), b: b1.clone() })?)?)?;
    let a2 = ex_a.record(&s(), Answer::Given(codes(&["H225", "H319"])))?;
    let now = Vote { section: s(), a: a2, b: b1.clone() };
    let fresh = f.ask(&now)?;
    let same_again = row.clone().into_current(&f, &Vote { section: s(), a: ex_a.record(&s(), Answer::Given(codes(&["H225", "H319", "H336"])))?, b: b1 }).is_ok();
    match row.into_current(&f, &now) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("the vote row says {:?}, a fresh vote says {:?}", cur.given(), fresh.given())),
        Ok(_) => runtime("same"),
        Err(Rejection::BasisChanged { .. }) if same_again => runtime("a re-drawn part is a changed basis; the same words again are not"),
        Err(other) => silent("design", &format!("{other} (same words again current: {same_again})")),
    }
    Ok(())
}
