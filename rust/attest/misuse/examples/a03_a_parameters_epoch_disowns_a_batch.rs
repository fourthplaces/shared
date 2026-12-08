// EXPECT: RUNTIME
// MISUSE: to disown a batch of bad answers, bump a settings entry: the old rows are AttestorChanged without deleting anything.
use misuse::*;
fn main() {
    let m = |epoch: &'static str| Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: "m-1", prompt: "p", schema: "{}", prompt_digest: "d", parameters: &[("epoch", epoch)] }).unwrap();
    let row = store(&m("1").record(&Word::new("x"), Answer::Given(1)).unwrap());
    if matches!(row.into_current(&m("2"), &Word::new("x")), Err(Rejection::AttestorChanged(_))) { runtime("epoch 1 rows are not current under epoch 2"); } else { silent("wrong-answer", "served"); }
}
