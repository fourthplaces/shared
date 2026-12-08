// EXPECT: SILENT wrong-answer
// MISUSE: `price::<0>` and `price::<500>` are two plain function pointers with one attestor id (name and version): a const generic is a setting
//   the identity cannot see. ACCEPTED: the version is the promise that the code is pure, and a setting belongs in the question (README, "A function").
//   Attack p5.
use misuse::*;
fn price<const LOADING: u64>(w: &Word) -> Answer<u64> { Answer::Given(w.0.len() as u64 * 1000 + LOADING) }
fn main() {
    let (zero, five) = (Function::new(crate_name!(), "price", "1", price::<0>).unwrap(), Function::new(crate_name!(), "price", "1", price::<500>).unwrap());
    let w = Word::new("a");
    let row = store(&zero.ask(&w).unwrap());
    match row.into_current(&five, &w) {
        Ok(cur) => silent("wrong-answer", &format!("a row made with loading 0 is current for loading 500: {:?} (fresh {:?})", cur.given(), five.ask(&w).unwrap().given())),
        Err(_) => runtime("refused"),
    }
}
