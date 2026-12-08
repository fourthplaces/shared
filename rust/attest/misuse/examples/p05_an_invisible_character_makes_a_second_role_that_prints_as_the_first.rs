// EXPECT: RUNTIME
// MISUSE: (was SILENT design in revision 4.) A zero-width space (U+200B) and a bidi override (U+202E) are neither whitespace nor `char::is_control`, so "triage" and "triage<ZWSP>" were two roles for one job
//   that print as one. Identifiers now follow UAX #31 / UTS #39 through the `unicode-security` crate (the identifier profile), so neither character is one an identifier may hold: refused, with the character named.
use misuse::*;
fn main() {
    let plain = Attestor::<Word, u64>::service(crate_name!(), "triage", "1");
    let hidden = Attestor::<Word, u64>::service(crate_name!(), "triage\u{200b}", "1");
    let bidi = Attestor::<Word, u64>::service(crate_name!(), "triage\u{202e}", "1");
    match (plain, hidden, bidi) {
        (Ok(_), Err(h), Err(b)) if h.to_string().contains("U+200B") && b.to_string().contains("U+202E") => runtime(&format!("{h} | {b}")),
        _ => silent("design", "an invisible character in a name was accepted"),
    }
}
