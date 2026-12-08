// A negative amount does not exist, so it cannot be offered: the way in is unsigned.
use budget::Usd;
fn main() {
    let _ = Usd::from_micro_usd(-1_i64);
}
