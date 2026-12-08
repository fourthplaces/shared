use budget::*;
struct R;
impl Metered for R { fn cost(&self) -> FailCost { FailCost::unknown() } }
fn main() {}
