// EXPECT: COMPILER E0308
// ERR: expected fn pointer
// MISUSE: a function that captures a value the identity does not know about (a Cell, a counter, a client, a threshold).
//   A function is a plain function pointer: a closure that captures is not one.
use misuse::*;
use std::cell::Cell;
fn main() {
    let k = Cell::new(1u64);
    let _ = Function::new(crate_name!(), "drift", "1", |_: &Word| Answer::Given(k.get()));
}
