// EXPECT: RUNTIME
// MISUSE: the gauntlet's p1_address: a function that reads the first normalised address of a pair. `#[question(upstream, set)]` ignored the order of the `Vec`, so the row computed for `[x, y]` was served for `[y, x]`, whose first is another address. An `AnswerSet`
//   has one order, fixed by what its members are, so both builds read the same first member. Gauntlet bug A.
use misuse::*;
#[derive(Question)] #[question(kind = "g.addr.v1", output = String)] struct Raw(String);
#[derive(Question)] #[question(kind = "g.dedup.v1", output = String)] struct Dedup { pair: std::collections::BTreeSet<String>, #[question(upstream, about = vec![Raw("r1".into()), Raw("r2".into())])] norms: AnswerSet<Attestation<Raw, String>> }
fn first(d: &Dedup) -> Answer<String> { match d.norms.iter().next().and_then(|a| a.given()) { Some(s) => Answer::Given(s.clone()), None => Answer::Declined { detail: "none".into() } } }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let norm: Attestor<Raw, String> = Attestor::service(crate_name!(), "norm", "1")?;
    let f = Function::new(crate_name!(), "first-line", "1", first)?;
    let (x, y) = (norm.record(&Raw("r1".into()), Answer::Given("1 MAIN STREET".into()))?, norm.record(&Raw("r2".into()), Answer::Given("900 OAK AVENUE".into()))?);
    let q = |v: [&Attestation<Raw, String>; 2]| Dedup { pair: ["r1".into(), "r2".into()].into(), norms: v.into_iter().cloned().collect() };
    let row = store(&f.ask(&q([&x, &y]))?);
    let reversed = q([&y, &x]);
    let fresh = f.ask(&reversed)?;
    match row.into_current(&f, &reversed) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("the row says {:?}, a fresh ask says {:?}", cur.given(), fresh.given())),
        Ok(cur) => runtime(&format!("one order for one set: {:?}", cur.given())),
        Err(e) => silent("design", &format!("{e}")),
    }
    Ok(())
}
