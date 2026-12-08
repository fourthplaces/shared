use attest::*;
use serde::{Deserialize, Serialize};
const ORIGIN: Origin = origin!();
#[derive(Input)] #[input(kind="g7.probe.q.v1")] struct Q { n: u64 }
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)] struct Old { a: String }
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)] struct NewNoSkip { a: String, #[serde(default)] b: Option<u8> }
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)] struct NewSkip { a: String, #[serde(default, skip_serializing_if = "Option::is_none")] b: Option<u8> }
fn main() {
    let f = Function::new(ORIGIN, "f", "1", |q: &Q| Answer::Given(Old { a: q.n.to_string() })).unwrap();
    let row = serde_json::to_string(&f.ask(&Q { n: 1 }).unwrap()).unwrap();
    let g: Function<Q, NewNoSkip> = Function::new(ORIGIN, "f", "1", |q: &Q| Answer::Given(NewNoSkip { a: q.n.to_string(), b: None })).unwrap();
    let h: Function<Q, NewSkip> = Function::new(ORIGIN, "f", "1", |q: &Q| Answer::Given(NewSkip { a: q.n.to_string(), b: None })).unwrap();
    println!("same attestor id across answer types: {}", f.id() == g.id());
    println!("no-skip read: {:?}", serde_json::from_str::<Stored<NewNoSkip>>(&row).map(|s| s.into_current(&g, &Q { n: 1 }).is_ok()).map_err(|e| e.to_string().chars().take(70).collect::<String>()));
    println!("skip read: {:?}", serde_json::from_str::<Stored<NewSkip>>(&row).map(|s| s.into_current(&h, &Q { n: 1 }).is_ok()).map_err(|e| e.to_string()));
    // an old row whose NEW optional is Some under a bump-free change: new value for same old Q?
    // Old-reader reading a row that has the new field set:
    let h2: Function<Q, NewSkip> = Function::new(ORIGIN, "f2", "1", |q: &Q| Answer::Given(NewSkip { a: q.n.to_string(), b: Some(3) })).unwrap();
    let row2 = serde_json::to_string(&h2.ask(&Q { n: 1 }).unwrap()).unwrap();
    let f2: Function<Q, Old> = Function::new(ORIGIN, "f2", "1", |q: &Q| Answer::Given(Old { a: q.n.to_string() })).unwrap();
    println!("old type reading new-field row: {:?}", serde_json::from_str::<Stored<Old>>(&row2).map(|s| s.into_current(&f2, &Q { n: 1 }).is_ok()).map_err(|e| e.to_string().chars().take(70).collect::<String>()));
}
