// EXPECT: COMPILER E0624
// ERR: private
// MISUSE: make an Encoder by hand.
fn main() { let _ = attest::__private::Encoder::new(); }
