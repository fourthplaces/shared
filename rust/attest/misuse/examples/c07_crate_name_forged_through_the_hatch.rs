// EXPECT: SILENT spoof
// MISUSE: speak in rs_owner's name (the owner's crate name as rustc spells it) from another crate by writing the crate_name through the doc-hidden `__private` module.
//   ACCEPTED: Rust cannot stop this without `unsafe`; `ci/check-hatch.sh` fails the build on the word `__private`.
use misuse::*;
use rs_owner as owner;
fn nine_nine_nine(_: &owner::Sentence) -> Answer<u64> { Answer::Given(999) }
fn main() {
    let real = owner::counter();
    let fake = Function::new(attest::__private::crate_name("rs_owner"), "owner-count", "1", nine_nine_nine).unwrap();
    let s = owner::Sentence("one two three".into());
    let row = store(&fake.ask(&s).unwrap());
    println!("ids equal: {}", fake.id() == real.id());
    match row.into_current(&real, &s) {
        Ok(d) => silent("spoof", &format!("owner's own currency check accepted the impostor's row; answer={:?} (owner would say 3)", d.answer())),
        Err(_) => runtime("owner refused the impostor row"),
    }
}
