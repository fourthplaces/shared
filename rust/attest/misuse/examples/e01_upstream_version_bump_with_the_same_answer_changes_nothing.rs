// EXPECT: RUNTIME
// MISUSE: early cutoff: the summariser is bumped to v2 and says the same words; the review that rests on the summary is still
//   current (the old design compared the upstream's attestor id and re-asked it).
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, u64> }
fn main() {
    let (v1, v2) = (len("1"), len("2"));
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let (s1, s2) = (v1.ask(&Word::new("abc")).unwrap(), v2.ask(&Word::new("abc")).unwrap());
    assert_ne!(s1.attestor(), s2.attestor());
    let made = review.record(&Review { page: Word::new("abc"), summary: s1.clone() }, Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &Review { page: Word::new("abc"), summary: s2.clone() }) {
        Ok(_) => runtime("new upstream version, same answer: the review is still current"),
        Err(why) => silent("churn", &format!("re-asked for nothing: {why}")),
    }
}
