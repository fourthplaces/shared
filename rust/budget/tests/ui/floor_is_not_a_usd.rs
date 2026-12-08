use budget::*;
fn total(s: Sum) -> Usd {
    match s {
        Sum::Final { total, .. } => total,
        Sum::Open { floor, .. } => floor,
    }
}
fn main() {}
