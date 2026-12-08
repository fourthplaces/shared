// EXPECT: RUNTIME
// MISUSE: the gauntlet's `quote` (bug B): an underwriter override for the OLD quote was held next to the NEW quote, and the offer came out 124150 instead of 129150 "asked without complaint". The relation lives on the field and is built from the
//   OTHER upstream field: `about = Override::of(&self.quote)`, so the override held must be the one for the quote held. Refused: no id, nothing asked.
use misuse::*;
#[derive(Question)] #[question(kind = "d.applicant.v1", output = ())] struct Applicant(String);
#[derive(Question)] #[question(kind = "d.quote.v1", output = u64)] struct QuoteQ { who: String }
#[derive(Question)] #[question(kind = "d.override.v1", output = i64)] struct Override { of_input: QuestionId, of_answer: AnswerDigest, #[question(upstream, about = self.of_input)] quote: Attestation<QuoteQ, u64> }
impl Override { fn of(q: &Attestation<QuoteQ, u64>) -> Override { Override { of_input: *q.question(), of_answer: *q.answer_digest(), quote: q.clone() } } }
#[derive(Question)] #[question(kind = "d.offer.v1", output = ())]
struct Offer { applicant: Applicant, #[question(upstream, about = QuoteQ { who: self.applicant.0.clone() })] quote: Attestation<QuoteQ, u64>, #[question(upstream, about = Override::of(&self.quote))] adjust: Option<Attestation<Override, i64>> }
fn main() {
    let rate: Attestor<QuoteQ, u64> = Attestor::service(crate_name!(), "rate", "1").unwrap();
    let uw: Attestor<Override, i64> = Attestor::human(crate_name!(), "uw:12", "guide").unwrap();
    let q = QuoteQ { who: "ann".into() };
    let (old, new) = (rate.record(&q, Answer::Given(129_150)).unwrap(), rate.record(&q, Answer::Given(124_150)).unwrap());
    let adj_for_old = uw.record(&Override::of(&old), Answer::Given(-5_000)).unwrap();
    let offer = |quote: &Attestation<QuoteQ, u64>, adj: Option<&Attestation<Override, i64>>| QuestionId::from_question(&Offer { applicant: Applicant("ann".into()), quote: quote.clone(), adjust: adj.cloned() }).is_ok();
    if offer(&old, Some(&adj_for_old)) && !offer(&new, Some(&adj_for_old)) && offer(&new, None) { runtime("the override of the old quote is accepted beside the old quote and refused beside the new one") } else { silent("wrong-answer", "an override for the OLD quote is held beside the NEW quote") }
}
