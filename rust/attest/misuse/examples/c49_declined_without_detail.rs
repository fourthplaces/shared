// EXPECT: SILENT design
// MISUSE: a Declined with an empty detail, and a sentinel Given(0). ACCEPTED: documented limit.
use misuse::*;
fn main() {
    let u = Answer::<u64>::Declined { detail: String::new() };
    silent("design", &format!("empty-detail Declined constructible: {u:?}; Given(0) is a sentinel the type cannot refuse"));
}
