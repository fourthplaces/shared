use attest::{origin, Answer, Attestor, Function, Input, InputId, Origin, Stored, Versioned};
use std::collections::BTreeSet;
use std::time::Instant;
const ORIGIN: Origin = origin!();
#[derive(Input)] #[input(kind = "t.q.v1")] struct Q { text: String }
fn main() {
    // H: set-valued state
    let a = Versioned::new("bl", "1", vec!["a".to_string(), "b".to_string()]).unwrap();
    let b = Versioned::new("bl", "1", vec!["b".to_string(), "a".to_string()]).unwrap();
    #[derive(Input)] #[input(kind = "t.s.v1")] struct S { k: String, #[input(state)] bl: Versioned<Vec<String>> }
    let f = Function::new(ORIGIN, "s", "1", |s: &S| Answer::Given(s.bl.value().len() as u64)).unwrap();
    let r = f.ask(&S { k: "k".into(), bl: a }).unwrap();
    let st: Stored<u64> = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    println!("state Vec reordered: {}", match st.into_current(&f, &S { k: "k".into(), bl: b }) { Ok(_) => "current", Err(_) => "stale (order matters inside Versioned values)" });
    // I: unicode normalisation
    let nfc = Q { text: "caf\u{e9}".into() }; let nfd = Q { text: "cafe\u{301}".into() };
    println!("NFC vs NFD same id: {}", InputId::of(&nfc) == InputId::of(&nfd));
    // J: unit / option answers
    let u: Attestor<Q, ()> = Attestor::service(ORIGIN, "u", "1").unwrap();
    match u.record(&nfc, Answer::Given(())) { Ok(a) => { let j = serde_json::to_string(&a).unwrap(); println!("unit answer row: {j}"); println!("unit reads back: {}", serde_json::from_str::<Stored<()>>(&j).map(|s| s.into_current(&u, &nfc).is_ok()).unwrap_or(false)); } Err(e) => println!("unit answer refused: {e}") }
    let o: Attestor<Q, Option<u32>> = Attestor::service(ORIGIN, "o", "1").unwrap();
    for ans in [Answer::Given(None), Answer::Given(Some(3)), Answer::NotGiven { detail: "x".into() }] {
        match o.record(&nfc, ans) { Ok(a) => { let j = serde_json::to_string(&a).unwrap(); let ok = serde_json::from_str::<Stored<Option<u32>>>(&j).map(|s| s.into_current(&o, &nfc).map(|a| format!("{:?}", a.answer())).unwrap_or("rej".into())); println!("Option answer -> {ok:?}") } Err(e) => println!("Option answer refused: {e}") }
    }
    // K: cost with 5 KB questions, 50k rows, full write+read+check
    let m: Attestor<Q, u64> = Attestor::service(ORIGIN, "m", "1").unwrap();
    let body: String = "lorem ipsum dolor sit amet ".repeat(200);
    let n = 50_000;
    let t = Instant::now();
    let mut rows = Vec::with_capacity(n);
    for i in 0..n { let q = Q { text: format!("{i}{body}") }; rows.push((q, 0)); }
    let ids = Instant::now(); for (q, _) in &rows { std::hint::black_box(InputId::of(q)); } let id_t = ids.elapsed();
    let rec = Instant::now(); let mut js = Vec::with_capacity(n);
    for (q, _) in &rows { js.push(serde_json::to_string(&m.record(q, Answer::Given(1)).unwrap()).unwrap()); } let rec_t = rec.elapsed();
    let rd = Instant::now(); let mut cur = 0;
    for ((q, _), j) in rows.iter().zip(&js) { if serde_json::from_str::<Stored<u64>>(j).unwrap().into_current(&m, q).is_ok() { cur += 1 } } let rd_t = rd.elapsed();
    println!("{n} questions of {} bytes: id {:?} ({:.1}us each), record+to_json {:?} ({:.1}us), read+check {:?} ({:.1}us), current {cur}; total {:?}", body.len(), id_t, id_t.as_micros() as f64 / n as f64, rec_t, rec_t.as_micros() as f64 / n as f64, rd_t, rd_t.as_micros() as f64 / n as f64, t.elapsed());
    let _ = BTreeSet::<u8>::new();
}
