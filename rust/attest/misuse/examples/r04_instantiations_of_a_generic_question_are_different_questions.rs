// EXPECT: RUNTIME
// MISUSE: one generic question type with ONE kind used for two jobs: Q<Name("lake")> and Q<Url("lake")>. The type parameter's own encoding carries its type's
//   name, so the instantiations do not share ids (the generic `Withdraw<Q, A>` kit in the fit relies on generics being allowed).
use misuse::*;
#[derive(Encode)] struct Name(String);
#[derive(Encode)] struct Url(String);
#[derive(Question)] #[question(kind = "m.generic.v1", output = ())] struct Q<T: Encode> { value: T }
fn main() {
    let a = QuestionId::from_question(&Q { value: Name("lake".into()) });
    let b = QuestionId::from_question(&Q { value: Url("lake".into()) });
    if a != b { runtime("the two instantiations are two questions"); } else { silent("wrong-answer", "one id for two jobs"); }
}
