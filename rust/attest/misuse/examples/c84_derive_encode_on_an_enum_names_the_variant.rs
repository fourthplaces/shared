// EXPECT: RUNTIME
// MISUSE: derive(Encode) on an enum (revision 2 refused it, "no caller has needed one yet"; a second domain did). The variant's NAME is in the id, so two
//   variants cannot collide, a field with the same bytes as another variant's cannot, and reordering the variants changes nothing.
use misuse::*;
#[derive(Encode)] enum Sev { Low, High, Other { note: String } }
#[derive(Question)] #[question(kind = "m.rated.v1", output = ())] struct Rated { sev: Sev }
fn main() {
    let id = |s| QuestionId::from_question(&Rated { sev: s });
    if id(Sev::Low) != id(Sev::High) && id(Sev::Other { note: "Low".into() }) != id(Sev::Low) && id(Sev::High) == id(Sev::High) {
        runtime("variants are different values, and a payload cannot pass for a variant name");
    } else { silent("wrong-answer", "two variants share an id"); }
}
