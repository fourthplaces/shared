// EXPECT: COMPILER E0277
// ERR: is not derived for the role
// MISUSE: make a float encodable by implementing Encode for a wrapper of it.
use misuse::*;
struct Money(f64);
impl Encode for Money { fn __encode(&self, _: &mut attest::__private::Encoder) {} }
fn main() {}
