use serde::{Deserialize, Serialize};

/// What an attestor said: a value, or an explicit "I declined to answer", with words.
///
/// There is no `Default` and no conversion from `Option`: a missing answer must say why it is
/// missing. The serialized shape is part of the stored format and is pinned by tests:
/// `{"given": <A>}` or `{"declined": {"detail": "..."}}`.
///
/// There is no category of not answering. A category is a list, and every list of reasons grows
/// (the first user who wanted `Insufficient` wrote `Refused`). A caller that must branch on *why*
/// there is no value puts the reasons in `A`, where they are typed by the one who reads them
/// (`enum Choice { Yes, No, Unsure }`), and a refusal is then a `Given`. What is left here is
/// "the attestor looked and produced nothing usable", with the words for a person to read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer<A> {
    /// The attestor answered.
    Given(A),
    /// The attestor looked and did not answer. `detail` is for people: it is kept and shown, and
    /// it is not part of the answer's digest (two refusals are one draw). A link to a refusal
    /// remembers its words, though, because a function may read them: what rests on a refusal is
    /// re-asked when it is reworded.
    Declined {
        /// What happened, in words.
        detail: String,
    },
}
