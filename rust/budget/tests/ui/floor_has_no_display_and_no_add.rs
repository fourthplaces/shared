use budget::*;
fn main() {
    let (floor, ceiling) = Sum::Final { total: Usd::ZERO, listed: Usd::ZERO }.bounds();
    let _ = format!("{floor}");
    let _ = floor + ceiling;
    let (a, _): (Usd, Usd) = Sum::Final { total: Usd::ZERO, listed: Usd::ZERO }.bounds();
}
