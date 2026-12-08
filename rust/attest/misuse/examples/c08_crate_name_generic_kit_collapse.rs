// EXPECT: SILENT spoof
// MISUSE: a downstream crate instantiates a generic kit that lives in a shared crate; the kit's `crate_name!()` stamps the KIT
//   crate's name, not the instantiating crate's. ACCEPTED: a kit takes a `CrateName` parameter (c08b); one that stamps its
//   own makes every instantiation speak as the kit.
use misuse::*;
use rs_owner as owner;
fn main() {
    let reference = owner::reference_model();
    let mine = owner::model_kit::<owner::Verdict, bool>("m-1", "P", "{}");
    println!("same id as the owner's reference attestor: {}", mine.id() == reference.id());
    let s = owner::Verdict("is this urgent".into());
    let forged = mine.record(&s, Answer::Given(true)).unwrap();
    let row: Stored<bool> = store(&forged);
    match row.into_current(&reference, &s) {
        Ok(_) => silent("spoof", "crate_name stamped by the kit crate, not by the instantiating crate: downstream rows are current for the owner's attestor"),
        Err(_) => runtime("owner refused"),
    }
}
