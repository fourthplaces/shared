// RETIRED with the outage half of the old `NoReply` (`new`, `is_permanent`; attest design D2): the library runs no call that can fail for a reason outside the data, so there is no outage to tell from a refusal and no wrapping that could turn one into the other. A crate that calls a model sorts its own call's failures in its own error type.
// EXPECT: RUNTIME
// MISUSE: the README's "share a ?" idiom wraps whatever the call returned in RecordFailed::new. A permanent refusal (a NaN) re-wrapped that way
//   used to become an outage, and the retry loop spun on it forever. Attack m03.
use misuse::*;
use std::fmt;
#[derive(Debug)] struct Mine(RecordFailed);
impl fmt::Display for Mine { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "my layer: {}", self.0) } }
impl std::error::Error for Mine { fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { Some(&self.0) } }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Question)] #[question(kind = "q.q.v1", output = f64)] struct Q(String);
    let f: Attestor<Q, f64> = Attestor::service(crate_name!(), "f", "1")?;
    let perm = || f.record(&Q("x".into()), Answer::Given(f64::NAN)).unwrap_err();
    let (direct, wrapped, in_mine) = (perm().is_permanent(), RecordFailed::new(perm()).is_permanent(), RecordFailed::new(Mine(perm())).is_permanent());
    let outage = RecordFailed::new(Mine(RecordFailed::new("provider down"))).is_permanent();
    if direct && wrapped && in_mine && !outage { runtime("permanent stays permanent through RecordFailed::new and through an error of the caller's own; an outage stays an outage") }
    else { silent("churn", &format!("direct={direct} wrapped={wrapped} in_mine={in_mine} outage={outage}")) }
    Ok(())
}
