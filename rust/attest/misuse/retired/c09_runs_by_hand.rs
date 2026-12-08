// EXPECT: COMPILER E0277
// ERR: Sealed
// MISUSE: implement Runs for your own type, to make something the library "runs" that the constructors did not build.
use misuse::*;
struct Mine;
impl Runs<Word, u64> for Mine { fn run(&self, _: &Word) -> Answer<u64> { Answer::Given(1) } }
fn main() {}
