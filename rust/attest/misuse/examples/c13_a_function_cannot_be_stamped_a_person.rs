// EXPECT: COMPILER E0599
// ERR: named `human`
// MISUSE: try to get a person out of a code path: `human` exists only for attestors whose answers come from outside, and a
//   function is not one. (Was SILENT spoof: the kind was a declaration the author could get wrong; now the constructor
//   picks the kind and the capability together.)
use misuse::*;
word_of!(bool);
fn main() { let _ = Function::<Word, bool>::human(crate_name!(), "person:craig", "g"); }
