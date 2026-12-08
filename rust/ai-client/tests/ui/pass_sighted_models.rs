// Both models can take a file, so this compiles: the same list is what the scout reads scanned pages with.
use ai_client::{Picture, Prompt, HAIKU_5_5, LUNA};

static READ: Prompt<Picture, ()> = Prompt::new("x", "Copy the words.", &[LUNA, HAIKU_5_5], 100);

fn main() {
    let _ = &READ;
}
