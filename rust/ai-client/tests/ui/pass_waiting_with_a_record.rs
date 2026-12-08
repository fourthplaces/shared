// The control: a give-up with its seconds and its record builds, so the two walls beside it fail for the zero and the empty record.
use ai_client::{GiveUp, Prompt, HAIKU_5_5};

static ASK: Prompt<(), ()> = Prompt::new("x", "Say one word.", &[HAIKU_5_5], 10).give_up_after(GiveUp::measured(60, "a record"));

fn main() {
    let _ = &ASK;
}
