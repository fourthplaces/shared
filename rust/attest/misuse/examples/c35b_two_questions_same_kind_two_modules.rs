// EXPECT: SILENT wrong-answer
// MISUSE: two question types, one kind, in two modules, with two functions sharing a name and version. ACCEPTED: needs two
//   coincidences in one crate; the same-module case does not compile (c35).
use misuse::*;
mod one { use misuse::*; #[derive(Question)] #[question(kind = "m.dup.v1", output = String)] pub struct A(pub String); }
mod two { use misuse::*; #[derive(Question)] #[question(kind = "m.dup.v1", output = String)] pub struct B(pub String); }
fn upper(a: &one::A) -> Answer<String> { Answer::Given(a.0.to_uppercase()) }
fn lower(b: &two::B) -> Answer<String> { Answer::Given(b.0.to_lowercase()) }
fn main() {
    let up = Function::new(crate_name!(), "case", "1", upper).unwrap();
    let lo = Function::new(crate_name!(), "case", "1", lower).unwrap();
    let row = store(&up.ask(&one::A("Ab".into())).unwrap());
    match row.into_current(&lo, &two::B("Ab".into())) {
        Ok(cur) => silent("wrong-answer", &format!("Upper's row is current for Lower: {:?}", cur.answer())),
        Err(_) => runtime("refused"),
    }
}
