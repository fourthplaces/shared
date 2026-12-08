// The other way in is a struct literal, and its field is private. It is its own program because a
// privacy error is reported only when nothing else failed, so beside `Cancel::new` it would not show.
use budget::Cancel;
fn f() -> Cancel {
    Cancel { off: Default::default() }
}
fn main() {}
