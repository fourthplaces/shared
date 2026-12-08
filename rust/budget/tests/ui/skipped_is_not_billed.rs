use budget::*;
fn took_the_money<T>(o: Once<T>) -> Billed<T> {
    match o {
        Once::Sent(b) => b,
        Once::Skipped(s) => s,
    }
}
fn main() {}
