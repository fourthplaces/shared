// EXPECT: COMPILER E0277
// ERR: is not derived for the role
// MISUSE: derive(Encode) (all fields written) and hand-write `Question` to name it, bypassing the kind-tagged encoding.
use misuse::*;
#[derive(Encode)] struct Q(String);
impl Question for Q { const KIND: &'static str = "m.q.v1"; type Output = (); }
fn main() {}
