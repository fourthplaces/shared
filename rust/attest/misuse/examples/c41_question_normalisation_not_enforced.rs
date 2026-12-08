// EXPECT: SILENT churn
// MISUSE: two spellings of one thing. ACCEPTED: fails safe; normalise before building the question.
use misuse::*;
fn main() {
    let ids: Vec<_> = ["HTTP://X", "http://x", "http://x/", " http://x"].iter().map(|s| QuestionId::from_question(&Word::new(s)).unwrap()).collect();
    let distinct = ids.iter().collect::<std::collections::HashSet<_>>().len();
    silent("churn", &format!("{distinct}/4 'same thing' spellings got different InputIds; nothing forces normalisation"));
}
