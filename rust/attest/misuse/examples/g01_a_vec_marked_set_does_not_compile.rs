// EXPECT: COMPILER msg
// ERR: `set` is gone
// MISUSE: the gauntlet's grading, recipe and address programs, step one: `#[question(set)]` on a `Vec`. The id ignored the order and the repeats while the function was handed the `Vec` as built, so a row computed for
//   `[a, b]` was served as current for `[b, a, a]`, which the function answers differently. The flag is a compile error that says what to write instead. Gauntlet bug A.
use misuse::*;
#[derive(Question)] #[question(kind = "g.tags.v1", output = ())] struct Tags { #[question(set)] tags: Vec<String> }
fn main() {}
