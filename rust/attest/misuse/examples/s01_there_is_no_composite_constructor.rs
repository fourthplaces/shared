// EXPECT: COMPILER E0599
// ERR: named `composite`
// MISUSE: bundle several attestors' ids into one attestor (a cascade, a vote). The bundle named its parts but rested on none of their answers, so a part drawn again was never noticed
//   (gauntlet bug D, p3_sds). The constructor is gone: the combination is a function over a question that rests on the parts' answers (s02).
use misuse::*;
word_of!(bool);
fn main() { let _ = Attestor::<Word, bool>::composite(crate_name!(), "vote", "1", &[*len("1").id()]); }
