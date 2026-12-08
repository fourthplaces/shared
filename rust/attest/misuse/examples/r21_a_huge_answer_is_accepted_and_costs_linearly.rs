// EXPECT: SILENT design
// MISUSE: a 8 MB answer (a page body stored as the answer). The id, the digest, the round trip and the serialization are linear in the size: measured and printed, not limited, because a number nobody can justify is a guess.
//   ACCEPTED: an answer is a small typed fact; the README says keep a body in your own table and answer with its hash.
use misuse::*;
word_of!(String);
fn main() {
    let a: Attestor<Word, String> = Attestor::service(crate_name!(), "body", "1").unwrap();
    let body = "x".repeat(8 * 1024 * 1024);
    let t = std::time::Instant::now();
    let made = a.record(&Word::new("x"), Answer::Given(body)).unwrap();
    let wrote = serde_json::to_string(&made).unwrap().len();
    eprintln!("8 MiB answer: {:?} to record and serialize ({wrote} bytes)", t.elapsed());
    silent("design", "an 8 MiB answer is accepted");
}
