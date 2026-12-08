// EXPECT: RUNTIME
// MISUSE: the gauntlet's recipe: two flour lines are not one. A `Vec` of answers is ordered and keeps its repeats, and the question names a line for each, so the row for `[flour]` is not about `[flour, flour]`, and a function that adds the lines says 1456, not 728.
//   Where a repeat should not count, say so with an `AnswerSet` (g03); the choice is in the question's type. Gauntlet bug A.
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "g.line.v1", output = u64)] struct Line(String);
#[derive(Question)] #[question(kind = "g.total.v1", output = u64)] struct Total { recipe: String, of: Vec<Line>, #[question(upstream, about = self.of.clone())] lines: Vec<Attestation<Line, u64>> }
fn total(t: &Total) -> Answer<u64> { Answer::Given(t.lines.iter().filter_map(|l| l.given()).sum()) }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let kcal: Attestor<Line, u64> = Attestor::service(crate_name!(), "kcal", "1")?;
    let f = Function::new(crate_name!(), "total", "1", total)?;
    let flour = kcal.record(&Line("flour".into()), Answer::Given(728))?;
    let q = |n: usize| Total { recipe: "cake".into(), of: vec![Line("flour".into()); n], lines: vec![flour.clone(); n] };
    let row = store(&f.ask(&q(1))?);
    let fresh = f.ask(&q(2))?;
    match row.into_current(&f, &q(2)) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("the row says {:?}, a fresh ask says {:?}", cur.given(), fresh.given())),
        Ok(_) => runtime("same"),
        Err(Rejection::DifferentQuestion(_)) => runtime("a repeat in an ordered list is another question: the question names a line for each, so the count is in its id"),
        Err(e) => silent("design", &format!("{e}")),
    }
    Ok(())
}
