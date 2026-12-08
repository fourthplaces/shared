// EXPECT: RUNTIME
// MISUSE: "café" as `caf` + the single letter e-acute (NFC) and as `cafe` + a combining acute accent (NFD) print the same and were two roles. Only the composed spelling is accepted (UAX #31 asks for one normalised form),
//   and the refusal says to write it composed. Applies to every identifier: a name, a version, a labeller, a state's name.
use misuse::*;
fn main() {
    let (nfc, nfd) = ("caf\u{e9}", "cafe\u{301}");
    let name = |n: &str| Attestor::<Word, u64>::service(crate_name!(), "n", "1").and(Function::new(crate_name!(), "f", n, |_: &Word| Answer::Given(1u64)));
    let all = [name(nfc).is_ok(), name(nfd).is_err(), Attestor::<Word, u64>::human(crate_name!(), nfd, "g").is_err(), Versioned::new("rules", nfd, ()).is_err(), Versioned::new(Box::leak(nfd.to_string().into_boxed_str()), "1", ()).is_err()];
    let why = Attestor::<Word, u64>::service(crate_name!(), nfd, "1").err().map(|e| e.to_string()).unwrap_or_default();
    if all.iter().all(|b| *b) && why.contains("NFC") { runtime(&format!("NFC accepted, NFD refused everywhere: {why}")) } else { silent("design", &format!("{all:?} {why}")) }
}
