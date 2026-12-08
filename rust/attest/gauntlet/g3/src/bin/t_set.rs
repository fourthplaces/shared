use attest::{Input, Versioned};
use std::collections::{BTreeSet, BTreeMap};
#[derive(Input)] #[input(kind = "t.s.v1")] struct S { k: String, #[input(state)] bl: Versioned<BTreeSet<String>>, #[input(state)] m: Versioned<BTreeMap<String, u32>> }
fn main() { let _ = Versioned::new("a", "1", BTreeSet::<String>::new()); }
