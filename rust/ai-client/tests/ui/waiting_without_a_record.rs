//! expect: a give-up states the record it was measured on
// A give-up with no record behind it is a bound sized by analogy; the speed branch lost live billed work to flat 60/30/15 s totals.
use ai_client::{GiveUp, Prompt, HAIKU_5_5};

static ASK: Prompt<(), ()> = Prompt::new("x", "Say one word.", &[HAIKU_5_5], 10).give_up_after(GiveUp::measured(60, ""));

fn main() {
    let _ = &ASK;
}
