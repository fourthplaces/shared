// EXPECT: SILENT design
// MISUSE: use a rejected row's answer anyway through unverified(). ACCEPTED: the name says it.
use misuse::*;
fn main() {
    let row = store(&len("1").ask(&Word::new("abc")).unwrap());
    let Err(why) = row.into_current(&len("2"), &Word::new("abc")) else { unreachable!() };
    silent("design", &format!("rejected row is still one call away from being used: {:?}", why.stored().unverified()));
}
