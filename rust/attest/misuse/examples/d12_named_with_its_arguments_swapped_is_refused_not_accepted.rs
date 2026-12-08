// EXPECT: RUNTIME
// MISUSE: `Question::named(a, b)` takes the fields in declaration order, so two strings can be swapped. The swap names another question than the held answer is about, so it is refused like any mismatch: a swapped `named` can make a question
//   unaskable, never make a wrong answer current.
use misuse::*;
#[derive(Question)] #[question(kind = "d.route.v1", output = u64)] struct Route { from: String, to: String, #[question(state)] table: Versioned<()> }
#[derive(Question)] #[question(kind = "d.fare.v1", output = ())] struct Fare { from: String, to: String, #[question(upstream, about = Route::named(self.to.clone(), self.from.clone()))] route: Attestation<Route, u64> }
fn main() {
    let r: Attestor<Route, u64> = Attestor::service(crate_name!(), "route", "1").unwrap();
    let ab = r.record(&Route { from: "a".into(), to: "b".into(), table: Versioned::new("t", "1", ()).unwrap() }, Answer::Given(5)).unwrap();
    match QuestionId::from_question(&Fare { from: "a".into(), to: "b".into(), route: ab }) { Err(e) => runtime(&format!("swapped arguments: refused ({e})")), Ok(_) => silent("wrong-answer", "a swapped `named` was accepted") }
}
