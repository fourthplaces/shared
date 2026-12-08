// EXPECT: SILENT spoof
// MISUSE: whoever can write the table can write a row that claims today's attestor and today's basis: the digest binds the
//   answer, not the provenance (there is no signature). ACCEPTED: the database is inside the trust boundary; the
//   library defends against stale and mistaken rows, not against a writer who knows the ids.
use misuse::*;
fn main() {
    let (l, w) = (len("1"), Word::new("abc"));
    let mut forged = serde_json::to_value(&l.ask(&w).unwrap()).unwrap();
    // the writer swaps in an answer of their choice and recomputes nothing the reader cannot recompute: they copy the digest of a row they made
    let theirs = serde_json::to_value(&draw().record(&w, Answer::Given(999)).unwrap()).unwrap();
    forged["answer"] = theirs["answer"].clone();
    forged["answer_digest"] = theirs["answer_digest"].clone();
    match serde_json::from_value::<Stored<u64>>(forged).map(|s| s.into_current(&l, &w)) {
        Ok(Ok(cur)) => silent("spoof", &format!("a hand-written row claiming len v1's ids is current: {:?}", cur.answer())),
        _ => runtime("refused"),
    }
}
