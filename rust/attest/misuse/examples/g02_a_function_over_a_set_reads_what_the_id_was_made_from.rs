// EXPECT: RUNTIME
// MISUSE: the gauntlet's grading probe: a function that reads the first tag and the count of tags. With a `BTreeSet` the question `[b, a, a]` IS the set {a, b}: one id, one value, so what the stored row says is what a fresh ask says.
//   (Before: `[b, a, a]` was served the row computed for `[a, b]`, `("a", 2)`, while a fresh ask gave `("b", 3)`.) Gauntlet bug A.
use misuse::*;
use std::collections::BTreeSet;
#[derive(Question)] #[question(kind = "g.tags2.v1", output = (String, u64))] struct Tags { tags: BTreeSet<String> }
fn first_and_count(t: &Tags) -> Answer<(String, u64)> { Answer::Given((t.tags.iter().next().cloned().unwrap_or_default(), t.tags.len() as u64)) }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let f = Function::new(crate_name!(), "first-and-count", "1", first_and_count)?;
    let tags = |xs: &[&str]| Tags { tags: xs.iter().map(|s| s.to_string()).collect() };
    let row = store(&f.ask(&tags(&["a", "b"]))?);
    let asked = tags(&["b", "a", "a"]);
    let fresh = f.ask(&asked)?;
    match row.into_current(&f, &asked) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("the row says {:?}, a fresh ask says {:?}", cur.given(), fresh.given())),
        Ok(cur) => runtime(&format!("one id, one value: row and fresh ask both say {:?}", cur.given())),
        Err(e) => silent("design", &format!("{e}")),
    }
    Ok(())
}
