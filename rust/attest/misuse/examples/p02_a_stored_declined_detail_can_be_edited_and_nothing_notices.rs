// EXPECT: SILENT design
// MISUSE: (weight audit pressure test.) `Declined { detail }` is words for a person and is not in the digest, so a row whose
//   detail was edited after the fact still reads, and is current. ACCEPTED by design (b03): the words are not evidence of
//   anything a row rests on. Anyone who needs the reason to be evidence puts it in `A`, where it is typed, hashed and read back.
use misuse::*;
fn main() {
    let d = draw();
    let w = Word::new("p");
    let row = serde_json::to_value(&d.record(&w, Answer::Declined { detail: "the model refused".into() }).unwrap()).unwrap();
    let mut edited = row.clone();
    edited["answer"]["declined"]["detail"] = json!("the person said yes");
    let stored: Stored<u64> = serde_json::from_value(edited).unwrap();
    match stored.into_current(&d, &w) {
        Ok(cur) => silent("design", &format!("an edited reason reads as current: {:?}", cur.answer())),
        Err(_) => runtime("an edited detail was refused"),
    }
}
