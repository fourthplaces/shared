// EXPECT: RUNTIME
// MISUSE: a `Vec` of answers is about a `Vec` of questions, one per position (a different order, or a different count, is refused); an `AnswerSet` is about a set of questions (any order, repeats fold). The count and the questions are in the
//   question's own fields. (The gauntlet's recipe lines and address pairs, after the `set` flag went.)
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "d.line.v1", output = u64)] struct Line(String);
#[derive(Question)] #[question(kind = "d.recipe.v1", output = ())] struct Recipe { lines: Vec<Line>, #[question(upstream, about = self.lines.clone())] list: Vec<Attestation<Line, u64>>, #[question(upstream, about = self.lines.clone())] set: AnswerSet<Attestation<Line, u64>> }
fn main() {
    let k: Attestor<Line, u64> = Attestor::service(crate_name!(), "kcal", "1").unwrap();
    let rec = |s: &str| k.record(&Line(s.into()), Answer::Given(1)).unwrap();
    let (flour, sugar) = (rec("flour"), rec("sugar"));
    let q = |lines: &[&str], list: &[&Attestation<Line, u64>], set: &[&Attestation<Line, u64>]| QuestionId::from_question(&Recipe { lines: lines.iter().map(|l| Line((*l).into())).collect(), list: list.iter().map(|a| (*a).clone()).collect(), set: set.iter().map(|a| (*a).clone()).collect() }).is_ok();
    let ok = q(&["flour", "sugar"], &[&flour, &sugar], &[&sugar, &flour, &flour]);
    let by_position = !q(&["flour", "sugar"], &[&sugar, &flour], &[&flour, &sugar]);
    let by_count = !q(&["flour", "sugar"], &[&flour], &[&flour, &sugar]);
    let set_missing = !q(&["flour", "sugar"], &[&flour, &sugar], &[&flour]);
    if ok && by_position && by_count && set_missing { runtime("list by position and count; set in any order, refused when a named question has no answer") } else { silent("wrong-answer", &format!("{ok} {by_position} {by_count} {set_missing}")) }
}
