// EXPECT: RUNTIME
// MISUSE: the gauntlet's grading report: `#[question(upstream, set)]` over `[a0, a1, a2, a3, a0]` had the id of `[a0, a1, a2, a3]` but the function counted five (`n = 5`) where the stored report said four. An `AnswerSet` is built without the repeat,
//   so the function counts four either way. Gauntlet bug A.
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "g.item.v1", output = u64)] struct Item(String);
#[derive(Question)] #[question(kind = "g.report.v1", output = u64)] struct Report { gold_set: String, items: Vec<Item>, #[question(upstream, about = self.items.clone())] scores: AnswerSet<Attestation<Item, u64>> }
fn count(r: &Report) -> Answer<u64> { Answer::Given(r.scores.iter().filter(|a| a.given().is_some()).count() as u64) }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let judge: Attestor<Item, u64> = Attestor::service(crate_name!(), "judge", "1")?;
    let f = Function::new(crate_name!(), "n", "1", count)?;
    let scores: Vec<Attestation<Item, u64>> = (0..4).map(|i| judge.record(&Item(format!("i{i}")), Answer::Given(i))).collect::<Result<_, _>>()?;
    let report = |v: &[Attestation<Item, u64>]| Report { gold_set: "g".into(), items: (0..4).map(|i| Item(format!("i{i}"))).collect(), scores: v.iter().cloned().collect() };
    let row = store(&f.ask(&report(&scores))?);
    let mut with_repeat = scores.clone();
    with_repeat.push(scores[0].clone());
    let asked = report(&with_repeat);
    let fresh = f.ask(&asked)?;
    match row.into_current(&f, &asked) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("the stored report counts {:?}, a fresh ask counts {:?}", cur.given(), fresh.given())),
        Ok(cur) => runtime(&format!("the repeat never reaches the function: both count {:?}", cur.given())),
        Err(e) => silent("design", &format!("{e}")),
    }
    Ok(())
}
