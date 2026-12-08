// EXPECT: SILENT design
// MISUSE: the name and the prompt are `&'static str` so they cannot be interpolated per question; the `version` and a person's `guidelines` are data (a hash of a file is a legitimate version), so they can.
//   1000 questions then make 1000 attestors and 1000 registry rows. ACCEPTED: loud in the registry (the row count), a review item; a rule that bans runtime versions would also ban the hash of a file.
use misuse::*;
fn main() {
    let ids: std::collections::HashSet<String> = (0..1000)
        .map(|i| { let v = format!("v{i}"); len(&v).id().to_string() })
        .collect();
    if ids.len() == 1000 { silent("design", "1000 questions, 1000 attestors"); } else { runtime("collapsed"); }
}
