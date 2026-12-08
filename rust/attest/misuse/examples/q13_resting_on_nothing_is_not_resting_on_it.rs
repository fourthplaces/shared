// EXPECT: RUNTIME
// MISUSE: Basis::rests_on(&None) and rests_on(&vec![]) were true for every row, including one that rests on nothing, so a missing answer read as a used one.
//   It is false when the argument stands for no answer. Attack m14.
use misuse::*;
fn main() {
    let b = Attestor::<Word, u64>::service(crate_name!(), "x", "1").unwrap().record(&Word::new("w"), Answer::Given(1)).unwrap();
    let (none, empty) = (b.basis().rests_on(&None::<Attestation<Word, u64>>), b.basis().rests_on(&Vec::<Attestation<Word, u64>>::new()));
    if !none && !empty { runtime("false for None and for an empty Vec") } else { silent("design", &format!("rests_on(None)={none} rests_on(empty)={empty}")) }
}
