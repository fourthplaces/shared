// A Usd is never negative, so the raw view is unsigned: the same type `from_micro_usd` takes, and
// not the signed number a database column holds.
use budget::Usd;
fn main() {
    let _signed: i64 = Usd::dollars(1).micro_usd();
}
