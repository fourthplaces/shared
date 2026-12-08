// EXPECT: RUNTIME
// MISUSE: u64::MAX, -1, i128::MIN and u128::MAX are four different numbers in a question and in an answer, however the type is widened.
use misuse::*;
// Two questions, one per answer type: a question names its answer type.
mod signed { use misuse::*; word_of!(i128); }
mod unsigned { use misuse::*; word_of!(u128); }
macro_rules! q { ($m:ident, $t:ty) => { mod $m { use misuse::*; #[derive(Question)] #[question(kind = "m.n.v1", output = ())] pub struct N(pub $t); } }; }
q!(a, u64); q!(b, i64); q!(c, i128); q!(d, u128);
fn main() {
    let ids = [QuestionId::from_question(&a::N(u64::MAX)).unwrap(), QuestionId::from_question(&b::N(-1)).unwrap(), QuestionId::from_question(&c::N(i128::MIN)).unwrap(), QuestionId::from_question(&d::N(u128::MAX)).unwrap()];
    let distinct = ids.iter().collect::<std::collections::HashSet<_>>().len();
    let at: Attestor<signed::Word, i128> = Attestor::service(crate_name!(), "n", "1").unwrap();
    let au: Attestor<unsigned::Word, u128> = Attestor::service(crate_name!(), "n", "1").unwrap();
    let digests = [at.record(&signed::Word::new("x"), Answer::Given(-1)).unwrap().answer_digest().to_string(), at.record(&signed::Word::new("x"), Answer::Given(i128::MIN)).unwrap().answer_digest().to_string(), au.record(&unsigned::Word::new("x"), Answer::Given(u128::MAX)).unwrap().answer_digest().to_string(), au.record(&unsigned::Word::new("x"), Answer::Given(u64::MAX as u128)).unwrap().answer_digest().to_string()];
    let distinct_d = digests.iter().collect::<std::collections::HashSet<_>>().len();
    if distinct == 4 && distinct_d == 4 { runtime("4 questions and 4 answers, all distinct"); } else { silent("wrong-answer", &format!("{distinct} distinct question ids, {distinct_d} distinct digests of 4")); }
}
