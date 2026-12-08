// EXPECT: SILENT spoof
// MISUSE: the README recipe is `const CRATE: CrateName = crate_name!();`. Written `pub const`, any dependent crate can build a Function with the owner's crate_name, name and
//   version, and the owner's own reader accepts its row. ACCEPTED, because Rust cannot hide a Copy value that was made public; `ci/check-hatch.sh` now
//   fails the build on a `pub` item of type `CrateName` (run on misuse/owner by the checks, where it must exit 1). Attack m07 / b04_pub_const_origin.
use misuse::*;
fn nine_nine_nine(_: &rs_owner::Sentence) -> Answer<u64> { Answer::Given(999) }
fn main() {
    let fake = Function::new(rs_owner::CRATE, "owner-count", "1", nine_nine_nine).unwrap();
    let q = rs_owner::Sentence("a b c".into());
    let row = store(&fake.ask(&q).unwrap());
    match row.into_current(&rs_owner::counter(), &q) {
        Ok(cur) => silent("spoof", &format!("owner's own reader accepted a dependent crate's row: {:?}", cur.given())),
        Err(_) => runtime("refused"),
    }
}
