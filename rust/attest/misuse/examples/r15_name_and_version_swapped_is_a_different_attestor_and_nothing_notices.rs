// EXPECT: SILENT design
// MISUSE: `Function::new(crate_name, "1", "word-count", f)`: two bare strings in the wrong order. It compiles, it is a consistent attestor (its rows are current for itself, nothing is served
//   wrong), and a bump of the "version" then changes the NAME, hence the role. ACCEPTED: the registry row (`"name":"1"`) shows it; a struct literal like `ModelConfig` would catch it at the price of a line.
use misuse::*;
fn main() {
    let swapped = Function::new(crate_name!(), "1", "len", |w: &Word| Answer::Given(w.0.len() as u64)).unwrap();
    let right = len("1");
    let ok = store(&swapped.ask(&Word::new("abc")).unwrap()).into_current(&swapped, &Word::new("abc")).is_ok();
    if ok && swapped.id() != right.id() && swapped.identity().role() != right.identity().role() { silent("design", "name and version swapped: a self-consistent attestor with another role"); } else { runtime("caught"); }
}
