// EXPECT: COMPILER E0277
// ERR: Sealed
// MISUSE: implement Hears for your own type, to get a `record` on a type the constructors did not build.
use misuse::*;
struct Mine;
impl Hears for Mine {}
fn main() {}
