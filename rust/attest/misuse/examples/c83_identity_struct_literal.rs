// EXPECT: COMPILER E0451
// ERR: private
// MISUSE: write an Identity literal (to claim any crate_name and name).
use misuse::*;
fn main() { let _ = Identity { kind: "human", crate_name: unimplemented!(), name_key: "name", name: "x".into(), parts: vec![] }; }
