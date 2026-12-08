// EXPECT: SILENT design
// MISUSE: the limit of the standard check. "cope" written wholly in Cyrillic (es, o, er, ie) is ONE script, so it passes "single script" and is a different, valid name that prints as the Latin "cope". Catching that
//   needs a whole-script confusables table (UTS #39 section 4), which this crate does not keep: the founder's rule is one standard check from a maintained crate, not a list of lookalikes. ACCEPTED.
use misuse::*;
fn main() {
    let latin = Attestor::<Word, u64>::service(crate_name!(), "cope", "1");
    let cyrillic = Attestor::<Word, u64>::service(crate_name!(), "\u{441}\u{43e}\u{440}\u{435}", "1");
    match (latin, cyrillic) {
        (Ok(l), Ok(c)) if l.identity().role() != c.identity().role() => silent("design", "an all-Cyrillic name that looks like a Latin one is a second, valid role"),
        _ => runtime("refused"),
    }
}
