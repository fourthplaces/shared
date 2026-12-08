use budget::*;
struct E;
impl MeteredErr for E { fn cost(&self) -> CallCost { CallCost::free() } }
fn main() {}
