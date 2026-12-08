// does a model's confidence (part of its answer) break early cutoff downstream?
use attest::{origin, Answer, Attestation, Attestor, Function, Input, Model, Origin, Stored};
use serde::{Deserialize, Serialize};
const ORIGIN: Origin = origin!();
#[derive(Input)] #[input(kind = "t.scan.v1")] struct Scan(String);
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)] struct Read { text: String, conf: f64 }
#[derive(Input)] #[input(kind = "t.total.v1")] struct Total { page: Scan, #[input(upstream)] read: Attestation<Scan, Read> }
fn model(rev: &'static str) -> Attestor<Scan, Read> { Attestor::model(ORIGIN, Model { name: "ocr", model: "m-1", prompt: "p", schema: "json", params: &[("epoch", rev)] }).unwrap() }
fn main() {
    let f = Function::new(ORIGIN, "len", "1", |t: &Total| Answer::Given(t.read.given().map(|r| r.text.len() as u64).unwrap_or(0))).unwrap();
    let q = || Scan("p".into());
    let m1 = model("1"); let m2 = model("2");
    let r1 = m1.record(&q(), Answer::Given(Read { text: "hello".into(), conf: 0.9731 })).unwrap();
    let t1 = f.ask(&Total { page: q(), read: r1 }).unwrap();
    let j = serde_json::to_string(&t1).unwrap();
    let r2 = m2.record(&q(), Answer::Given(Read { text: "hello".into(), conf: 0.9702 })).unwrap();
    let s: Stored<u64> = serde_json::from_str(&j).unwrap();
    match s.into_current(&f, &Total { page: q(), read: r2 }) { Ok(_) => println!("cutoff held"), Err(w) => println!("downstream stale though text identical: {w}") }
}
