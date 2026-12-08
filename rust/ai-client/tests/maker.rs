//! A prompt's reader is independent of a worker when no model on the prompt's list shares a maker with it (`Prompt::independent_of`).
//! The supervisor asks this at construction; these cases are the ones it relies on.

use ai_client::{Maker, Prompt, SameMaker, HAIKU_5_5, LUNA, MERCURY_2_5};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code, reason = "read through its schema only")]
struct Reply {
    word: String,
}

static HAIKU_ONLY: Prompt<Question, Reply> = Prompt::new("maker", "Say one word.", &[HAIKU_5_5], 100);
static LUNA_THEN_HAIKU: Prompt<Question, Reply> = Prompt::new("maker", "Say one word.", &[LUNA, HAIKU_5_5], 100);

#[test]
fn a_reader_from_another_maker_is_independent() {
    let worker = [LUNA.maker(), MERCURY_2_5.maker()];
    assert_eq!(HAIKU_ONLY.independent_of(&worker), Ok(()));
}

#[test]
fn a_reader_from_the_workers_maker_is_refused_and_named() {
    let worker = [HAIKU_5_5.maker()];
    let Err(same) = HAIKU_ONLY.independent_of(&worker) else { panic!("a reader of the worker's own maker was called independent") };
    assert_eq!(same, SameMaker { reader: HAIKU_5_5 });
    assert_eq!(same.reader.maker(), Maker::Anthropic);
    assert_eq!(same.to_string(), "the reader (anthropic/claude-haiku-5.5@minimal) and the worker are both made by anthropic");
}

#[test]
fn any_model_on_the_list_that_shares_a_maker_refuses_the_whole_prompt() {
    let Err(same) = LUNA_THEN_HAIKU.independent_of(&[Maker::Anthropic]) else { panic!("the second model on the list shares a maker and was missed") };
    assert_eq!(same.reader, HAIKU_5_5, "the model that shares it is the one reported, not the first on the list");
}

#[test]
fn a_worker_that_states_no_makers_is_not_refused() {
    assert_eq!(LUNA_THEN_HAIKU.independent_of(&[]), Ok(()));
}
