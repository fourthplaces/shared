// A switch exists only for the Spend `cancellable` made it with: there is no `Cancel::new`.
use budget::Cancel;
fn f() -> Cancel {
    Cancel::new()
}
fn main() {}
