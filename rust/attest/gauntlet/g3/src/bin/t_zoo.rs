use attest::{Encode, Input, InputId};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Encode)] struct Rect { x: u32, y: u32, w: u32, h: u32 }
#[derive(Encode)] struct Date { y: u16, m: u8, d: u8 }
#[derive(Encode)] enum Kind { Invoice, Receipt { currency: String }, Other(String) }
#[derive(Input)] #[input(kind = "zoo.a.v1")] struct A { r: Rect, arr: Vec<u32>, date: Date, k: Kind, o: Option<String>, b: bool, i: i64, #[input(set)] bm: BTreeMap<String,u32>, v: Vec<Vec<u8>>, s: &'static str }
#[derive(Input)] #[input(kind = "zoo.b.v1")] struct B { t: (u32, u32) }
fn main() {
    let a = A { r: Rect{x:1,y:2,w:3,h:4}, arr:vec![1,2,3,4], date: Date{y:2026,m:3,d:4}, k: Kind::Receipt{currency:"USD".into()}, o: None, b: true, i: -5, bm: BTreeMap::new(), v: vec![vec![1]], s: "lit" };
    println!("{}", InputId::of(&a));
    let _ = (B { t: (1, 2) }, BTreeSet::<u8>::new());
}
