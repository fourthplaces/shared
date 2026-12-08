use budget::*;
fn main() { let _ = Hold::flat(Usd::dollars(1)); let _ = Hold::declared(1); let _ = Hold::try_flat(Usd::ZERO); }
