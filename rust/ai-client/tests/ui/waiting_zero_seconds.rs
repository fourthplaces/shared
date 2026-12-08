//! expect: a zero give-up would abandon every call
// A give-up of zero seconds would abandon every call after it was paid for. Refused where the prompt is built, in a const or a static.
use ai_client::{GiveUp, Prompt, HAIKU_5_5};

static ASK: Prompt<(), ()> = Prompt::new("x", "Say one word.", &[HAIKU_5_5], 10).give_up_after(GiveUp::measured(0, "a record"));

fn main() {
    let _ = &ASK;
}
