// EXPECT: SILENT churn
// MISUSE: A rests on B and B rests on A across rounds. ACCEPTED: fails safe; every round leaves the other stale.
use misuse::*;
#[derive(Question)] #[question(kind = "m.a.v1", output = u64)] struct QA { n: u64, #[question(upstream, about = QB { n: self.n, a: None })] b: Option<Attestation<QB, u64>> }
#[derive(Question)] #[question(kind = "m.b.v1", output = u64)] struct QB { n: u64, #[question(upstream, about = QA { n: self.n, b: None })] a: Option<Attestation<QA, u64>> }
fn main() {
    let a: Attestor<QA, u64> = Attestor::service(crate_name!(), "a", "1").unwrap();
    let b: Attestor<QB, u64> = Attestor::service(crate_name!(), "b", "1").unwrap();
    let mut a_att = a.record(&QA { n: 0, b: None }, Answer::Given(0)).unwrap();
    let mut stale = 0;
    for i in 1..=5u64 {
        let b_att = b.record(&QB { n: 0, a: Some(a_att.clone()) }, Answer::Given(i)).unwrap();
        let next_a = a.record(&QA { n: 0, b: Some(b_att.clone()) }, Answer::Given(i)).unwrap();
        if !b_att.basis().rests_on(&next_a) { stale += 1; }
        a_att = next_a;
    }
    silent("churn", &format!("A rests on B and B rests on A: nothing refuses the cycle, and every round leaves the other stale ({stale}/5)"));
}
