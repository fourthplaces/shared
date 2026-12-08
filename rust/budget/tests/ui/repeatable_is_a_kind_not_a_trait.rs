use budget::*;
struct R;
impl Metered for R { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::unknown() } }
impl Repeatable for R {}
impl Effect for R {}
fn main() {}
