// EXPECT: RUNTIME
// MISUSE: the same kit written the way the README says: the caller passes its own CrateName, so the caller speaks in its own name.
use misuse::*;
use rs_owner as owner;
fn main() {
    let reference = owner::reference_model();
    let mine = owner::model_kit_with_origin::<owner::Verdict, bool>(crate_name!(), "m-1", "P", "{}");
    if mine.id() != reference.id() { runtime("the instantiating crate's rows are its own attestor's"); } else { silent("spoof", "ids crossed"); }
}
