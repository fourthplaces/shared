use budget::*;
struct Both;
impl Metered for Both { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::unknown() } }
impl Metered for Both { type Kind = Effect; fn cost(&self) -> CallCost { CallCost::unknown() } }
fn main() {}
