use budget::*;
fn f(o: Once<u8>) { let _ = *o; let _ = o.unwrap(); }
fn main() {}
