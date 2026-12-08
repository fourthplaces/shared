use attest::{origin, Answer, Attestor, Input, Model, Origin, Stored};
const ORIGIN: Origin = origin!();
#[derive(Input)]
#[input(kind = "t.scan.v1")]
struct Scan(String);
fn main() {
    let ocr: Attestor<Scan, String> = Attestor::model(ORIGIN, Model { name: "ocr", model: "m-1", prompt: "p", schema: "text", params: &[] }).unwrap();
    let q = Scan("x".into());
    let a = ocr.record(&q, Answer::Given("TOTAL $1,2O4.50".to_string())).unwrap();
    let j = serde_json::to_string(&a).unwrap();
    let t = j.replace("1,2O4.50", "9,999.99");
    println!("{t}");
    let s: Result<Stored<String>, _> = serde_json::from_str(&t);
    match s { Err(e) => println!("deser err: {e}"), Ok(s) => match s.into_current(&ocr, &q) { Ok(a) => println!("CURRENT {:?}", a.given()), Err(w) => println!("rej {w}") } }
}
