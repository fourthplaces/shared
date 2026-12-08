// `Charge::Unknown { bound }` is the hold the call was admitted under, the same type `pay` takes,
// so comparing it with a bare `Usd` does not compile.
use budget::ledger::Charge;
use budget::Usd;
fn main() {
    let _ = Charge::Unknown { bound: Usd::dollars(1) };
}
