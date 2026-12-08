// EXPECT: SILENT wrong-answer
// MISUSE: a function that reads a global it was not given: an atomic that changes after the identity was fixed. ACCEPTED:
//   a function pointer cannot capture, but it can name a `static`; the version is the author's promise (c17b is the
//   capture, which does not compile).
use misuse::*;
use std::sync::atomic::{AtomicU64, Ordering};
static K: AtomicU64 = AtomicU64::new(1);
fn read_k(_: &Word) -> Answer<u64> { Answer::Given(K.load(Ordering::SeqCst)) }
fn main() {
    let f = Function::new(crate_name!(), "drift", "1", read_k).unwrap();
    let w = Word::new("x");
    let row = store(&f.ask(&w).unwrap());
    K.store(2, Ordering::SeqCst);
    match row.into_current(&f, &w) {
        Ok(cur) => silent("wrong-answer", &format!("stale row {:?} is current although the function now says {:?}", cur.answer(), f.ask(&w).unwrap().answer())),
        Err(_) => runtime("refused"),
    }
}
