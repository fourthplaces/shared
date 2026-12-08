// EXPECT: COMPILER E0277
// ERR: is not derived for the role
// MISUSE: (was: a hand-written encode that forgot `qty`): write the question by hand.
use misuse::*;
struct Order { sku: String, qty: u64 }
impl Encode for Order {
    fn __encode(&self, e: &mut attest::__private::Encoder) { let _ = (&self.sku, &self.qty); }
}
fn main() {}
