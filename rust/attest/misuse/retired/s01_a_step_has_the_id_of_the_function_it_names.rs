// RETIRED with the removal of `Attestor::composite` and `AttestorId::step` (gauntlet fix D): a step has the id of the function it names: AttestorId::step went with composite (see s01_there_is_no_composite_constructor).
// EXPECT: RUNTIME
// MISUSE: a part of a composite that is only named gets the id the same name and version has as a function, so making it real later changes nothing.
use misuse::*;
fn nothing(_: &Word) -> Answer<u64> { Answer::Given(1) }
fn main() {
    let step = AttestorId::step(origin!(), "parse", "4").unwrap();
    let real = Function::new(origin!(), "parse", "4", nothing).unwrap();
    let service = Attestor::<Word, u64>::service(origin!(), "parse", "4").unwrap();
    if step == *real.id() && step != *service.id() { runtime("step == function, step != service"); } else { silent("spoof", "step ids crossed kinds"); }
}
