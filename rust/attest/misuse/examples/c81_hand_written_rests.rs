// EXPECT: COMPILER E0277
// ERR: is not derived for the role
// MISUSE: make your own type something a question can rest on.
use misuse::*;
struct Mine;
impl Rests for Mine { fn __links(&self, _: &str, _: &mut Vec<Link>) {} }
fn main() {}
