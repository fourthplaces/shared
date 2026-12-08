// EXPECT: RUNTIME
// MISUSE: two upstream fields of ONE type, answered by one role (before/after, left/right), traded. The id is the same (what the
//   question is about has not moved) and the same two answers are still on the basis, but a row for (a, b) is not current for (b, a):
//   the basis files each answer under the field that held it, and the refusal names the fields. Attack m01 / p8 / b01 / b01_swap.
use misuse::*;
#[derive(Question)] #[question(kind = "q.delta.v1", output = i64)]
struct Delta { about: String, #[question(upstream, about = Word::new("a"))] before: Attestation<Word, u64>, #[question(upstream, about = Word::new("a"))] after: Attestation<Word, u64> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let score = draw();
    let delta: Attestor<Delta, i64> = Attestor::service(crate_name!(), "delta", "1")?;
    let (small, big) = (score.record(&Word::new("a"), Answer::Given(2))?, score.record(&Word::new("a"), Answer::Given(8))?);
    let q = |b: &Attestation<Word, u64>, a: &Attestation<Word, u64>| Delta { about: "page".into(), before: b.clone(), after: a.clone() };
    let (grow, shrink) = (q(&small, &big), q(&big, &small));
    let same_id = QuestionId::from_question(&grow).unwrap() == QuestionId::from_question(&shrink).unwrap();
    let row = store(&delta.record(&grow, Answer::Given(6))?);
    match row.into_current(&delta, &shrink) {
        Ok(cur) => silent("wrong-answer", &format!("the +6 row is current for the question that is now -6: {:?}", cur.answer())),
        Err(why) => {
            let text = why.to_string();
            assert!(same_id && text.contains("before:") && text.contains("after:"), "{same_id} {text}");
            runtime(&format!("same id, refused, and the refusal names the fields: {text}"));
        }
    }
    Ok(())
}
