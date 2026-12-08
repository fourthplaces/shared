use attest::{origin, Answer, Attestor, Function, Input, Model, Origin, Stored};
use serde::{Deserialize, Serialize};
const ORIGIN: Origin = origin!();
#[derive(Input)] #[input(kind = "t.q.v1")] struct Q(String);
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)] struct Pt { lat: f64, lon: f64, big: u64, small: i64 }
fn main() {
    // params order
    let a: Attestor<Q, u8> = Attestor::model(ORIGIN, Model { name: "m", model: "m-1", prompt: "p", schema: "s", params: &[("a", "1"), ("b", "2")] }).unwrap();
    let b: Attestor<Q, u8> = Attestor::model(ORIGIN, Model { name: "m", model: "m-1", prompt: "p", schema: "s", params: &[("b", "2"), ("a", "1")] }).unwrap();
    println!("params order same id: {}", a.id() == b.id());
    let dup = Attestor::<Q, u8>::model(ORIGIN, Model { name: "m", model: "m-1", prompt: "p", schema: "s", params: &[("a", "1"), ("a", "2")] });
    println!("duplicate param key: {}", match dup { Ok(_) => "accepted".to_string(), Err(e) => format!("refused: {e}") });
    let ws = Attestor::<Q, u8>::model(ORIGIN, Model { name: "m", model: "m-1", prompt: "p ", schema: "s", params: &[] }).unwrap();
    let ws0 = Attestor::<Q, u8>::model(ORIGIN, Model { name: "m", model: "m-1", prompt: "p", schema: "s", params: &[] }).unwrap();
    println!("trailing space in prompt same id: {}", ws.id() == ws0.id());
    // random f64 round trips through stored JSON
    let m: Attestor<Q, Pt> = Attestor::service(ORIGIN, "svc", "1").unwrap();
    let q = Q("x".into());
    let mut x: u64 = 0x9E3779B97F4A7C15; let (mut ok, mut refused, mut bad_read, mut served_diff) = (0, 0, 0, 0);
    for i in 0..200_000u64 {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        let y = x.wrapping_mul(0x2545F4914F6CDD1D);
        let (lat, lon) = (f64::from_bits(x), f64::from_bits(y));
        let p = Pt { lat, lon, big: y, small: x as i64 };
        match m.record(&q, Answer::Given(p.clone())) {
            Err(_) => refused += 1,
            Ok(att) => {
                let j = serde_json::to_string(&att).unwrap();
                match serde_json::from_str::<Stored<Pt>>(&j) { Err(_) => bad_read += 1, Ok(s) => match s.into_current(&m, &q) { Ok(a) => { if a.given() == Some(&p) { ok += 1 } else { served_diff += 1 } }, Err(_) => bad_read += 1 } }
            }
        }
        let _ = i;
    }
    println!("random f64 pairs: ok {ok}, refused at record {refused}, unreadable {bad_read}, read back DIFFERENT {served_diff}");
    // store mangling
    let p = Pt { lat: 1.0, lon: -0.0, big: u64::MAX, small: i64::MIN };
    let att = m.record(&q, Answer::Given(p.clone())).unwrap();
    let j = serde_json::to_string(&att).unwrap();
    println!("{j}");
    let try_read = |label: &str, j: &str| match serde_json::from_str::<Stored<Pt>>(j) { Err(e) => println!("{label}: unreadable: {e}"), Ok(s) => match s.into_current(&m, &q) { Ok(a) => println!("{label}: current, same value: {}", a.given() == Some(&p)), Err(w) => println!("{label}: rejected {w}") } };
    try_read("as written", &j);
    try_read("1.0 -> 1 (JS/db normalisation)", &j.replace("\"lat\":1.0", "\"lat\":1"));
    try_read("-0.0 -> 0.0", &j.replace("-0.0", "0.0"));
    try_read("u64::MAX as 1.8446744073709552e19 (JS number)", &j.replace("18446744073709551615", "18446744073709552000"));
    let v: serde_json::Value = serde_json::from_str(&j).unwrap();
    try_read("round-tripped through serde_json::Value (key sort, preserve?)", &serde_json::to_string(&v).unwrap());
    try_read("pretty printed", &serde_json::to_string_pretty(&v).unwrap());
    // sqlite/pg jsonb style: numbers as f64 for ints
    let mangled = j.replace("-9223372036854775808", "-9223372036854775808.0");
    try_read("i64::MIN written as float literal", &mangled);
    // function with const generic reading
    fn price<const N: u64>(q: &Q) -> Answer<u64> { Answer::Given(q.0.len() as u64 * N) }
    let f0 = Function::new(ORIGIN, "price", "1", price::<0>).unwrap();
    let f500 = Function::new(ORIGIN, "price", "1", price::<500>).unwrap();
    let r = f0.ask(&q).unwrap();
    let s: Stored<u64> = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    println!("const-generic: row from price<0> read through price<500>: {}", match s.into_current(&f500, &q) { Ok(a) => format!("CURRENT {:?} (500-version would say {:?})", a.given(), f500.ask(&q).unwrap().given()), Err(_) => "stale".into() });
}
