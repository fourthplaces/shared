//! expect: a model that cannot see a file cannot read a page
// Mercury takes text only. A page-reading prompt whose list holds it is refused where the prompt is written, not by the vendor after the request is paid for.
use ai_client::{Picture, Prompt, LUNA, MERCURY_2_5};

static READ: Prompt<Picture, ()> = Prompt::new("x", "Copy the words.", &[LUNA, MERCURY_2_5], 100);

fn main() {
    let _ = &READ;
}
