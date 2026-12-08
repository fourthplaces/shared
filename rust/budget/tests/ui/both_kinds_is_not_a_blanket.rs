use budget::*;
fn assert_repeatable<T: Metered<Kind = Repeatable>>() {}
fn main() { assert_repeatable::<MeteredFailure<u8>>(); }
