//! The size refusal is a policy ceiling, and its words must not claim more (external audit finding 1, 2026-10-09). `largest_input` reads a
//! window in tokens as a count of bytes; bytes over it prove nothing about tokens, so "certainly too big" and "fits no model" are false
//! sentences, not rounding. A comment is not behaviour, so this reads the source: the day someone writes the old proof back, it goes red.
//! The same for `Picture::pdf_page`, which takes the maker's word that the bytes are one page and does not open a PDF.

const PROMPT: &str = include_str!("../src/prompt.rs");
const ANSWER: &str = include_str!("../src/answer.rs");
const PICTURE: &str = include_str!("../src/picture.rs");

#[test]
fn the_size_refusal_is_called_a_policy_ceiling() {
    assert!(PROMPT.contains("POLICY CEILING"), "largest_input must say it is a policy ceiling, not a proof");
    for lie in ["certainly too big", "fits no model", "a token is never fewer than one byte and so"] {
        assert!(!PROMPT.contains(lie), "prompt.rs claims a proof the size check cannot make: {lie:?}");
    }
}

#[test]
fn input_too_big_does_not_claim_no_model_could_take_it() {
    assert!(!ANSWER.contains("Fits no model of the list"), "Reason::InputTooBig claims a proof the policy ceiling cannot make");
}

#[test]
fn a_picture_says_it_is_one_page_on_its_makers_word() {
    assert!(PICTURE.contains("on its maker") || PICTURE.contains("maker's word"), "Picture must say one page is the maker's claim");
    assert!(!PICTURE.contains("so a request cannot carry bytes of another kind"), "Picture claims a guarantee pdf_page does not give");
}
