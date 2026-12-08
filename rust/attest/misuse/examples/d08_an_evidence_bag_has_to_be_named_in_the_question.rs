// EXPECT: RUNTIME
// MISUSE: the limit of `about`, stated. The answers an edge rests on are whichever lookups the caller gathered; nothing else in the question says which, so there is nothing to hold them to. The question has to NAME them
//   (`consulted`), which puts them in its id: a lookup more is another question, where it used to be the same question with a changed basis. (The fit's Edge, GroupPair, Arrival, Seat.shortlist, TopicPair, Followed.) The
//   alternative, an `about` that means "any", is the unchecked path this design removes.
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "d.ask.v1", output = u64)] struct Ask(String);
#[derive(Question)] #[question(kind = "d.edge.v1", output = bool)] struct Edge { child: String, consulted: Vec<Ask>, #[question(upstream, about = self.consulted.clone())] justified_by: Vec<Attestation<Ask, u64>> }
fn main() {
    let g: Attestor<Ask, u64> = Attestor::service(crate_name!(), "geocode", "1").unwrap();
    let edge: Attestor<Edge, bool> = Attestor::service(crate_name!(), "edge", "1").unwrap();
    let lk = g.record(&Ask("panajachel".into()), Answer::Given(1)).unwrap();
    let with = Edge { child: "c".into(), consulted: vec![Ask("panajachel".into())], justified_by: vec![lk.clone()] };
    let without = Edge { child: "c".into(), consulted: vec![], justified_by: vec![] };
    let row = store(&edge.record(&with, Answer::Given(true)).unwrap());
    match row.into_current(&edge, &without) { Err(Rejection::DifferentQuestion(_)) => runtime("forgetting a lookup is another question, not a changed basis"), _ => silent("design", "same question") }
}
