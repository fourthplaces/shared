//! A USER of the `attest` crate. RootSignal words live here and nowhere else.
//!
//! Every record the sort called `decided`, and every `workaround` / `does-not-fit` finding, is
//! written below as a use of the crate. Run it: `cargo run --example rootsignal_fit`.
//! Each section ends in a `demo` that asserts the behaviour the sort said was missing (not current
//! on an attestor bump, on an upstream move, never re-asked, and so on).
//!
//! What the crate did NOT take: see `BELONGS_TO_THE_USER` at the bottom. The short rule used
//! throughout:
//!   * the QUESTION (what is being asked)      -> the fields of a `Question`, none left out
//!   * the ATTESTOR (who answers, at what rev) -> `Function::new` / `Attestor::model / human / service`
//!   * what it RESTS ON (upstream answers, outside state at a version)
//!     -> `#[question(upstream, about = ...)]` / `#[question(state)]` fields
//!     An upstream field says what its answer is about, from the question's own fields. Each field below is
//!     tagged by how that went: [clean] the fields were already there; [named] the question did not say what
//!     the answer is about, so a field that says it was ADDED (a missing field the old crate let through);
//!     [evidence] the answers are a bag the caller gathered, so the question had to NAME them (they are in its id now).
//!   * the clock, rows, generations, actors, retention -> the caller's own columns
//!
//! There is no kit here: no wrapper type per kind of attestor, no wrapper function per constructor.
//! The few helpers below are the caller's storage (a row, a registry row, a hash), not the crate's.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "an example asserts by panicking: a demo that fails is the report")]

use attest::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------------------
// The caller's own small things. None of them wraps the crate.
// ---------------------------------------------------------------------------------------

const CRATE: CrateName = crate_name!();

/// Every constructor here is given filled-in parts; a demo that built one with a blank part would be a bug in the demo.
fn must<T>(built: Result<T, IdentityError>) -> T {
    built.expect("identity parts are filled in")
}

/// The one setting every judge in the fit is called with.
const T0: &[(&str, &str)] = &[("temperature", "0")];

type Hash = [u8; 32];

fn hash(s: &str) -> Hash {
    Sha256::digest(s.as_bytes()).into()
}

fn hex(h: &Hash) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

/// Stand-in for a database round trip: what comes back is a `Stored`, never an `Attestation`.
fn store<Q: Question, A: Serialize + DeserializeOwned>(d: &Attestation<Q, A>) -> Stored<A> {
    serde_json::from_str(&serde_json::to_string(d).unwrap()).unwrap()
}

/// The registry row every attestor gets once, so an id can be explained and two ids diffed.
/// Replaces `layer_id` (label only), ai-client's fingerprint columns, and the "what changed in this bump" gap.
fn registry_row<Q: Question, A>(d: &Reader<Q, A>) -> (String, serde_json::Value) {
    (d.id().to_string(), serde_json::to_value(d.identity()).unwrap())
}

/// Which fields differ between two registered identities: the record of a bump.
fn what_changed(a: &serde_json::Value, b: &serde_json::Value) -> Vec<String> {
    let (a, b) = (a.as_object().unwrap(), b.as_object().unwrap());
    let mut out: Vec<String> = a.keys().chain(b.keys()).filter(|k| a.get(*k) != b.get(*k)).cloned().collect();
    out.sort();
    out.dedup();
    out
}

/// The row key: a row is about one question AND one attestor, so a lookup before asking needs both.
/// `Err` when the question holds an answer about the wrong thing: there is no key to look up, so nothing is read or paid for.
fn row_key<Q: Question, A>(d: &Reader<Q, A>, q: &Q) -> Result<(QuestionId, AttestorId), WrongQuestion> {
    Ok((QuestionId::from_question(q)?, *d.id()))
}

/// The second index: "the last answer of this ROLE to this question". The row key above misses after a bump (the new
/// attestor has a new id); this one still finds the previous row, so it can be shown while the refresh runs, and
/// `into_current` on it says `AttestorChanged`. A role is its kind, the crate that wrote it and its name.
fn role_key<Q: Question, A>(d: &Reader<Q, A>, q: &Q) -> Result<(QuestionId, String), WrongQuestion> {
    let role = d.identity().role();
    Ok((QuestionId::from_question(q)?, serde_json::to_string(&role).unwrap()))
}

/// TTL is the caller's: the crate has no clock. An answer "remembered until T" is the stored answer plus T.
struct Row<A> {
    stored: Stored<A>,
    until: Option<i64>,
}
enum NotCurrent<A> {
    Expired(Box<Stored<A>>),
    Rejected(Rejection<A>),
}
impl<A> Row<A> {
    fn current<Q: Question>(self, d: &Reader<Q, A>, i: &Q, now: i64) -> Result<Attestation<Q, A>, NotCurrent<A>> {
        if matches!(self.until, Some(u) if now >= u) {
            return Err(NotCurrent::Expired(Box::new(self.stored)));
        }
        self.stored.into_current(d, i).map_err(NotCurrent::Rejected)
    }
}

/// One-hash questions, so each kind of thing still gets its own kind.
macro_rules! hashed {
    ($t:ident, $kind:literal, $out:ty) => {
        #[derive(Clone, Copy, Question)]
        #[question(kind = $kind, output = $out)]
        pub(crate) struct $t(pub(crate) Hash);
    };
}

/// Withdrawal: a person says an earlier answer no longer stands. It is itself an answer, given by a
/// `human`, about one specific earlier answer: the question names the target's question, attestor AND the
/// target's answer (so a withdrawal of one draw is not a withdrawal of another, and two withdrawals are two
/// rows), and the target is also the basis, so the withdrawal goes not-current by itself if that answer is re-made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Withdrawn {
    because: String,
}
#[derive(Question)]
#[question(kind = "kit.withdraw.v1", output = Withdrawn)]
struct Withdraw<Q: Question, A> {
    of_input: QuestionId,
    of_attestor: AttestorId,
    of_answer: AnswerDigest,
    // [clean] the question already carries the id of what it withdraws
    #[question(upstream, about = self.of_input)]
    target: Attestation<Q, A>,
}
impl<Q: Question, A: Clone> Withdraw<Q, A> {
    fn of(target: &Attestation<Q, A>) -> Self {
        Withdraw { of_input: *target.question(), of_attestor: *target.attestor(), of_answer: *target.answer_digest(), target: target.clone() }
    }
}

/// The two shapes an attestor has in a signature: one the library runs, one whose answers are handed in.
type Func<Q, A> = Function<Q, A>;
type Told<Q, A> = Attestor<Q, A>;

fn refused(why: &str) -> Answer<()> {
    Answer::Declined { detail: why.into() }
}

// =======================================================================================
// corpus
// =======================================================================================
mod corpus {
    use super::*;

    // A question names its answer type, so the one set of archived bytes that is asked two things (what the document says,
    // where its chunks lie) is two questions.
    hashed!(ArchivedBytes, "corpus.archived-bytes.v1", DocFacts);
    hashed!(ChunkBoundsOf, "corpus.chunk-bounds.v1", Vec<(u64, u64)>);
    hashed!(DocId, "corpus.doc.v1", Memo);
    hashed!(ChunkText, "corpus.chunk-text.v1", Vec<f32>);
    hashed!(StatementText, "corpus.statement-text.v1", Vec<f32>);

    // -- layer_id: the attestor registry ---------------------------------------------------
    // Before: a digest and a label; no `at`, no `by`, no record of WHAT changed.
    // Now: every layer is an Attestor, its id IS the layer id, and `registry_row` writes the Identity beside it
    // once. `at` and `by` are that registry table's own columns (a clock, an operator): the user's.

    // -- document + capture ---------------------------------------------------------------
    // document: an answer about archived bytes given by CODE (cleaner + date source together). The version
    // carries both revisions, so bumping either is a new attestor and old rows are AttestorChanged instead of
    // silently kept. (There is no composite: neither step has an answer of its own to rest on.)
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct DocFacts {
        pub(crate) main_text_digest: String,
        pub(crate) title: Option<String>,
        pub(crate) byline: Option<String>,
        pub(crate) published_on: Option<String>,
        pub(crate) tier: String,
        pub(crate) lang: Option<String>,
    }
    pub(crate) fn document_decider(cleaner_rev: &str, date_source_rev: &str) -> Told<ArchivedBytes, DocFacts> {
        must(Attestor::service(CRATE, "document", &format!("clean-{cleaner_rev}-and-date-source-{date_source_rev}")))
    }

    /// First capture wins. A later, different reading under the same attestor is not stored, but it is no
    /// longer a unit struct either: both answers are in hand (a stochastic attestor is a draw, not a function).
    pub(crate) struct MetadataDiffers<'a, A> {
        pub(crate) kept: &'a Answer<A>,
        pub(crate) offered: &'a Answer<A>,
    }
    pub(crate) fn second_sample<'a, Q: Question, A: PartialEq>(kept: &'a Attestation<Q, A>, offered: &'a Attestation<Q, A>) -> Option<MetadataDiffers<'a, A>> {
        assert_eq!((kept.question(), kept.attestor()), (offered.question(), offered.attestor()));
        (kept.answer() != offered.answer()).then(|| MetadataDiffers { kept: kept.answer(), offered: offered.answer() })
    }

    // capture outcome (Landed | Empty | Oversize): a code answer about one archive attempt. The size cut-off is
    // read by the function, so it is in the question: two cut-offs are two questions, not one function with a
    // hidden constant (a function pointer has nowhere to hide one).
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Capture {
        Landed,
        Empty,
        Oversize,
    }
    #[derive(Question)]
    #[question(kind = "corpus.attempt.v1", output = Capture)]
    pub(crate) struct Attempt {
        pub(crate) digest: Hash,
        pub(crate) bytes: u64,
        pub(crate) oversize_bytes: u64,
    }
    pub(crate) fn capture_rules(rev: &str) -> Func<Attempt, Capture> {
        must(Function::new(CRATE, "capture-size-rules", rev, |a| {
            Answer::Given(match a.bytes {
                0 => Capture::Empty,
                n if n > a.oversize_bytes => Capture::Oversize,
                _ => Capture::Landed,
            })
        }))
    }

    // -- chunk + vectors ------------------------------------------------------------------
    // chunk: the chunker (and the sentence splitter inside it) finally has a version; it had none.
    pub(crate) fn chunker(rev: &str) -> Func<ChunkBoundsOf, Vec<(u64, u64)>> {
        must(Function::new(CRATE, "chunker-and-sentence-splitter", rev, |_| Answer::Given(vec![(0, 100)])))
    }
    // chunk_vector, statement_vector: the embedder is a per-row attestor, so `meta(vector_model, dims)` stops
    // being a database-wide singleton and two embedders can share a table while a backfill runs.
    pub(crate) fn embedder(model_name: &str, dims: u64) -> Told<ChunkText, Vec<f32>> {
        let dims = dims.to_string();
        must(Attestor::model(CRATE, ModelConfig { name: "chunk-embedder", model: model_name, prompt: "embed", schema: r#"{"type":"vector"}"#, prompt_digest: "d", parameters: &[("dims", &dims)] }))
    }
    pub(crate) fn statement_embedder(model_name: &str, dims: u64) -> Told<StatementText, Vec<f32>> {
        let dims = dims.to_string();
        must(Attestor::model(CRATE, ModelConfig { name: "statement-embedder", model: model_name, prompt: "embed", schema: r#"{"type":"vector"}"#, prompt_digest: "d", parameters: &[("dims", &dims)] }))
    }

    // -- extraction_memo + memo_refusal + statement + mention + response edge (Words) ---------
    // The extraction LAYER is model + parse code + admit code. Admit was in no key; now it is a setting of the model
    // (the README's own advice: the code that parses the reply is one of the knobs that changes what you get back).
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Reading {
        pub(crate) start: u64,
        pub(crate) end: u64,
        pub(crate) class: String,
        pub(crate) as_of: Option<String>,
        pub(crate) proposition: String,
        pub(crate) mentions: Vec<String>,
        pub(crate) reply_to_words: Option<String>,
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Memo {
        pub(crate) readings: Vec<Reading>,
    }
    pub(crate) type Layer = Attestation<DocId, Memo>;
    pub(crate) fn extraction_layer(model_rev: &str, prompt: &'static str, parse_rev: &str, admit_rev: &str) -> Told<DocId, Memo> {
        let m: Told<DocId, Memo> =
            must(Attestor::model(CRATE, ModelConfig {
                name: "extraction-model",
                model: model_rev,
                prompt,
                schema: r#"{"readings":[]}"#,
                prompt_digest: "d", parameters: &[("temperature", "0"), ("parse", parse_rev), ("admit", admit_rev)],
            }));
        m
    }

    /// A statement is named by WHERE it is (document + span), never by what a model decided about it, so a
    /// re-extraction with a different reading keeps the id and paid verdicts about it stay reachable.
    /// (was: StatementId hashed class, as_of and names: model answers inside an identity.)
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Encode)]
    pub(crate) struct StatementRef {
        pub(crate) doc: Hash,
        pub(crate) start: u64,
        pub(crate) end: u64,
    }

    // memo_refusal: the code gate that follows a model proposal. An answer of its own, resting on the memo it
    // judged, with the reason as a typed answer. (The only stored model-then-code cascade; now it is a chain.)
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Gate {
        Admitted,
        NotOnPage,
        MentionNotInSentence,
        AsOfNotOnPage,
        DatelineNotInLead,
        SameStatement,
    }
    #[derive(Question)]
    #[question(kind = "corpus.proposal.v1", output = Gate)]
    pub(crate) struct Proposal {
        pub(crate) at: StatementRef,
        // [clean] the memo is about the page, and the question names a span of the page
        #[question(upstream, about = DocId(self.at.doc))]
        pub(crate) memo: Layer,
        pub(crate) page_has_quote: bool,
    }
    pub(crate) fn admit_gate(rev: &str) -> Func<Proposal, Gate> {
        must(Function::new(CRATE, "admit", rev, |p| Answer::Given(if p.page_has_quote { Gate::Admitted } else { Gate::NotOnPage })))
    }

    // mention_resolution: one layer, resting on the live topics table and gazetteer at the revisions it read.
    // When either moves the row is BasisChanged, so `Unresolved` is no longer "final under the layer".
    // mention_candidate (an index of Ambiguous) is derived beside its question: stays out.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Resolution {
        Is(String),
        Ambiguous(Vec<String>),
        Unresolved,
    }
    #[derive(Question, Clone)]
    #[question(kind = "corpus.mention.v1", output = Resolution)]
    pub(crate) struct Mention {
        pub(crate) spelled: String,
        pub(crate) context: Hash,
        #[question(state)]
        pub(crate) topics: Versioned<()>,
        #[question(state)]
        pub(crate) gazetteer: Versioned<()>,
    }
    pub(crate) type Resolver = Attestation<Mention, Resolution>;
    pub(crate) fn resolver(prompt: &'static str) -> Told<Mention, Resolution> {
        must(Attestor::model(CRATE, ModelConfig { name: "resolver", model: "resolver-model-2026-06-01", prompt, schema: r#"{"resolution":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }

    // -- verdicts: four kinds, four attestors --------------------------------------------------
    // One judging layer for four prompts meant bumping Belongs re-asked SameFact, Bearing and TargetOf.
    // Each kind is its own attestor and its own Question type, so a bump re-asks only that kind.

    // Belongs: (subject topic, sentence). The subject's meaning is in topics, so it is state it rests on.
    #[derive(Question)]
    #[question(kind = "corpus.belongs.v1", output = bool)]
    pub(crate) struct BelongsQ {
        pub(crate) subject: String,
        #[question(state)]
        pub(crate) subject_meaning: Versioned<()>,
        pub(crate) sentence: Hash,
    }
    pub(crate) fn belongs_judge(prompt: &'static str) -> Told<BelongsQ, bool> {
        must(Attestor::model(CRATE, ModelConfig { name: "belongs", model: "judge-model-2026-06-01", prompt, schema: r#"{"belongs":"bool"}"#, prompt_digest: "d", parameters: T0 }))
    }

    // SameFact: an unordered pair (a set, so symmetry is in the question's type, not in a sort the caller must
    // remember), resting on the extraction of each side, so a re-extraction re-asks instead of orphaning.
    #[derive(Question, Clone)]
    #[question(kind = "corpus.same-fact.v1", output = bool)]
    pub(crate) struct SamePair {
        // [named] a set of statements, not a pair type whose members nothing outside the crate can read: neither a function
        // nor an `about` could get at the two documents. A set is symmetric and can be read.
        pub(crate) pair: BTreeSet<StatementRef>,
        // The memos are as unordered as the pair: the question asked the other way round holds the same two.
        #[question(upstream, about = self.pair.iter().map(|s| DocId(s.doc)).collect::<Vec<_>>())]
        pub(crate) memos: AnswerSet<Layer>,
    }
    pub(crate) type SameVerdict = Attestation<SamePair, bool>;
    pub(crate) fn same_judge(prompt: &'static str) -> Told<SamePair, bool> {
        must(Attestor::model(CRATE, ModelConfig { name: "same-fact", model: "judge-model-2026-06-01", prompt, schema: r#"{"same":"bool"}"#, prompt_digest: "d", parameters: T0 }))
    }

    // Bearing: judged between two GROUPS. The question is the two membership sets, directional (from -> to), and it
    // rests on the Same verdicts that made the groups. Retract a Same and the groups change: the question itself
    // changes (new id) and the stored basis no longer matches. (was: stored against one member pair, symmetric key.)
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Bearing {
        Supports,
        Contradicts,
        Neither,
    }
    #[derive(Question)]
    #[question(kind = "corpus.bearing.v1", output = Bearing)]
    pub(crate) struct GroupPair {
        pub(crate) from: BTreeSet<StatementRef>,
        pub(crate) to: BTreeSet<StatementRef>,
        // [evidence] the Same verdicts that made the groups are a bag nothing else in the question names, so the
        // question names them: which pairs were judged is now part of its id.
        pub(crate) sames_of: Vec<SamePair>,
        #[question(upstream, about = self.sames_of.clone())]
        pub(crate) sames: Vec<SameVerdict>,
    }
    pub(crate) fn bearing_judge(prompt: &'static str) -> Told<GroupPair, Bearing> {
        must(Attestor::model(CRATE, ModelConfig { name: "bearing", model: "judge-model-2026-06-01", prompt, schema: r#"{"bearing":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }

    // TargetOf: (target words, replying url, candidate). A miss is the absence of a row, not a No.
    #[derive(Question)]
    #[question(kind = "corpus.target-of.v1", output = bool)]
    pub(crate) struct TargetQ {
        pub(crate) target_and_url: Hash,
        pub(crate) candidate: Hash,
    }
    pub(crate) fn target_judge(prompt: &'static str) -> Told<TargetQ, bool> {
        must(Attestor::model(CRATE, ModelConfig { name: "target-of", model: "judge-model-2026-06-01", prompt, schema: r#"{"target":"bool"}"#, prompt_digest: "d", parameters: T0 }))
    }

    // -- verdict Retracted / generation+1, and a person ASSERTING an answer --------------------
    // Retract = a `human` answer resting on the exact answer it withdraws. Assert = the same `human` answering
    // the same question. Which one wins is the reader's rule: operator beats model while current. Re-asking
    // the model after a retraction can no longer undo a person, because the person's row is a different attestor's.
    pub(crate) fn operator<Q: Question<Output = A>, A: Serialize + DeserializeOwned + PartialEq>() -> Told<Q, A> {
        must(Attestor::human(CRATE, "operator:pseudonym-7", "operator-guide-2026-09"))
    }
    pub(crate) fn effective<'a, Q: Question, A>(model_says: Option<&'a Attestation<Q, A>>, operator_says: Option<&'a Attestation<Q, A>>) -> Option<&'a A> {
        operator_says.and_then(|a| a.given()).or_else(|| model_says.and_then(|a| a.given()))
    }

    // Dead (Refused, Garbled, TooLong): Refused and Garbled are `Declined`. TooLong is a prior code answer
    // ("does it fit") the judge rests on, not a model failure. The limit is read by the function, so it is in the question.
    // Revival is below, with the fault register.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Fits {
        Yes,
        TooLong { tokens: u64 },
    }
    #[derive(Question)]
    #[question(kind = "corpus.case.v1", output = Fits)]
    pub(crate) struct Case {
        pub(crate) digest: Hash,
        pub(crate) tokens: u64,
        pub(crate) limit_tokens: u64,
    }
    pub(crate) fn fits(rev: &str) -> Func<Case, Fits> {
        must(Function::new(CRATE, "fits-in-context", rev, |c| {
            Answer::Given(if c.tokens > c.limit_tokens { Fits::TooLong { tokens: c.tokens } } else { Fits::Yes })
        }))
    }

    pub(crate) fn demo() {
        // layer bump is now a recorded, explainable event
        let e1 = extraction_layer("m-1", "prompt A", "p1", "a1");
        let e2 = extraction_layer("m-1", "prompt A", "p1", "a2"); // only the admit code changed
        assert_ne!(e1.id(), e2.id(), "admit code is now part of the layer key");
        let (id, ident) = registry_row(&e1);
        assert!(id.starts_with("at1:"));
        assert_eq!(ident["kind"], "model");
        let (_, ident2) = registry_row(&e2);
        assert_eq!(what_changed(&ident, &ident2), vec!["param:admit"], "and the registry diff now says WHICH setting moved (the admit code)");

        // memo: a stored memo is AttestorChanged under the bumped layer
        let doc = DocId(hash("doc-1"));
        let memo = Memo { readings: vec![Reading { start: 0, end: 9, class: "claim".into(), as_of: None, proposition: "p".into(), mentions: vec![], reply_to_words: None }] };
        let d1 = e1.record(&doc, Answer::Given(memo.clone())).unwrap();
        let stored = store(&d1);
        assert!(stored.clone().into_current(&e1, &doc).is_ok());
        assert!(matches!(stored.clone().into_current(&e2, &doc), Err(Rejection::AttestorChanged(_))));
        // the code that only checks rows is handed a Reader, which cannot ask or record; it outlives the Attestor
        let checker = Reader::clone(&e1);
        assert!(stored.into_current(&checker, &doc).is_ok());

        // gate rests on the memo it judged: re-extract and the gate row is BasisChanged
        let gate = admit_gate("1");
        let at = StatementRef { doc: doc.0, start: 0, end: 9 };
        let proposal = |memo: &Attestation<DocId, Memo>| Proposal { at, memo: memo.clone(), page_has_quote: true };
        let g = gate.ask(&proposal(&d1)).unwrap();
        assert_eq!(g.answer(), &Answer::Given(Gate::Admitted));
        let memo2 = Memo { readings: vec![] };
        let d1b = e1.record(&doc, Answer::Given(memo2)).unwrap();
        assert!(matches!(store(&g).into_current(&gate, &proposal(&d1b)), Err(Rejection::BasisChanged { .. })));
        // the memo of ANOTHER page cannot be held by a proposal at this page: the proposal has no id, so there is no row to serve
        let other_page = e1.record(&DocId(hash("doc-9")), Answer::Given(memo.clone())).unwrap();
        assert!(QuestionId::from_question(&proposal(&other_page)).is_err(), "was served as current: a gate on doc-1 resting on doc-9's memo");
        assert!(gate.ask(&proposal(&other_page)).is_err());

        // StatementRef is stable across re-extraction; SameFact over it re-asks only because its basis moved
        let judge = same_judge("Same fact?");
        let (a, b) = (at, StatementRef { doc: hash("doc-2"), start: 3, end: 7 });
        let m2 = e1.record(&DocId(hash("doc-2")), Answer::Given(memo.clone())).unwrap();
        let pair = |a, b, am: &Attestation<DocId, Memo>, bm: &Attestation<DocId, Memo>| SamePair {
            pair: [a, b].into(),
            memos: [am.clone(), bm.clone()].into_iter().collect(),
        };
        let same = judge.record(&pair(a, b, &d1, &m2), Answer::Given(true)).unwrap();
        // asked the other way round: same question
        assert!(store(&same).into_current(&judge, &pair(b, a, &m2, &d1)).is_ok(), "symmetry is in the question");
        // and the same memo handed in twice is one memo, before the question is built
        let twice: AnswerSet<Layer> = [d1.clone(), d1.clone()].into_iter().collect();
        assert_eq!((twice.len(), twice.iter().count()), (1, 1));
        assert!(!twice.is_empty() && AnswerSet::<Layer>::from_iter([]).is_empty());
        assert!(matches!(store(&same).into_current(&judge, &pair(a, b, &d1b, &m2)), Err(Rejection::BasisChanged { .. })));

        // Bearing between groups: retract a Same and the stored Bearing stops matching
        let bj = bearing_judge("Bearing?");
        let q = GroupPair { from: [a].into(), to: [b].into(), sames_of: vec![pair(a, b, &d1, &m2)], sames: vec![same.clone()] };
        let bearing = bj.record(&q, Answer::Given(Bearing::Supports)).unwrap();
        assert!(store(&bearing).into_current(&bj, &q).is_ok());
        // [evidence] the Same was retracted: the question that named it is gone, so this is another question (it used to be
        // the same question with a changed basis). The stored Bearing is not served; it is simply not about this question.
        let q2 = GroupPair { from: [a].into(), to: [b].into(), sames_of: vec![], sames: vec![] };
        assert!(matches!(store(&bearing).into_current(&bj, &q2), Err(Rejection::DifferentQuestion(_))));
        // direction is part of the question
        let rev = GroupPair { from: [b].into(), to: [a].into(), sames_of: vec![pair(a, b, &d1, &m2)], sames: vec![same.clone()] };
        assert!(matches!(store(&bearing).into_current(&bj, &rev), Err(Rejection::DifferentQuestion(_))));

        // every upstream field of this module, held an answer about the wrong thing: no id, so nothing is asked or served
        assert!(QuestionId::from_question(&pair(a, b, &d1, &other_page)).is_err(), "SamePair.memos: a memo of doc-9 for a pair of doc-1 and doc-2");
        assert!(QuestionId::from_question(&GroupPair { from: [a].into(), to: [b].into(), sames_of: vec![pair(a, b, &d1, &m2)], sames: vec![] }).is_err(), "GroupPair.sames: a named pair with no verdict");
        let mut wrong_target = Withdraw::of(&same);
        wrong_target.of_input = *d1.question();
        assert!(QuestionId::from_question(&wrong_target).is_err(), "Withdraw.target: it names one question and holds the answer to another");

        // retract + assert
        let wh = must(Attestor::<Withdraw<SamePair, bool>, Withdrawn>::human(CRATE, "operator:pseudonym-7", "operator-guide-2026-09"));
        wh.record(&Withdraw::of(&same), Answer::Given(Withdrawn { because: "wrong".into() })).unwrap();
        assert_eq!(effective(Some(&same), None), Some(&true));
        let op_says_no = operator::<SamePair, bool>().record(&pair(b, a, &m2, &d1), Answer::Given(false)).unwrap();
        assert_eq!(effective(Some(&same), Some(&op_says_no)), Some(&false), "a person's word outranks the model, and survives a re-ask");

        // vectors: per-row attestor
        let v1 = embedder("embed-small-2026-01", 384);
        let v2 = embedder("embed-small-2026-01", 768);
        let text = ChunkText(hash("chunk"));
        let row = store(&v1.record(&text, Answer::Given(vec![0.1, 0.2])).unwrap());
        assert!(row.clone().into_current(&v1, &text).is_ok());
        assert_ne!(row_key(&v1, &text), row_key(&v2, &text), "a bump misses under the (question, attestor) key");
        assert_eq!(role_key(&v1, &text), role_key(&v2, &text), "and finds the previous row under the (question, role) one");
        let Err(Rejection::AttestorChanged(old)) = row.into_current(&v2, &text) else { panic!() };
        assert!(matches!(old.unverified(), Answer::Given(v) if v.len() == 2), "old vector still readable while the backfill runs");
        let statement_vector = statement_embedder("embed-small-2026-01", 384);
        let statement = StatementText(hash("statement"));
        assert!(store(&statement_vector.record(&statement, Answer::Given(vec![0.3])).unwrap()).into_current(&statement_vector, &statement).is_ok());

        // document: first capture wins; a differing second sample is reported with both answers
        let dd = document_decider("c1", "d1");
        let bytes = ArchivedBytes(hash("bytes"));
        let facts = |t: &str| DocFacts { main_text_digest: "x".into(), title: Some(t.into()), byline: None, published_on: None, tier: "meta".into(), lang: None };
        let one = dd.record(&bytes, Answer::Given(facts("A"))).unwrap();
        let two = dd.record(&bytes, Answer::Given(facts("B"))).unwrap();
        let differs = second_sample(&one, &two).expect("the two readings differ");
        assert_ne!(differs.kept, differs.offered);
        assert!(matches!(store(&one).into_current(&document_decider("c2", "d1"), &bytes), Err(Rejection::AttestorChanged(_))), "cleaner bump = new attestor");

        // capture + chunker are code with revs now, and the size cut-off is part of the question
        let cr = capture_rules("1");
        let attempt = |bytes, limit| Attempt { digest: hash("a"), bytes, oversize_bytes: limit };
        assert_eq!(cr.ask(&attempt(0, 10_000_000)).unwrap().answer(), &Answer::Given(Capture::Empty));
        assert_eq!(cr.ask(&attempt(5_000_000, 10_000_000)).unwrap().answer(), &Answer::Given(Capture::Landed));
        assert_eq!(cr.ask(&attempt(5_000_000, 1_000_000)).unwrap().answer(), &Answer::Given(Capture::Oversize));
        assert_ne!(QuestionId::from_question(&attempt(5_000_000, 10_000_000)), QuestionId::from_question(&attempt(5_000_000, 1_000_000)), "a new cut-off is a new question");
        assert_ne!(chunker("1").id(), chunker("2").id());

        // mention_resolution: the topics table moved, so `Unresolved` is re-asked
        let rz = resolver("Resolve.");
        let m = |rev: &str| Mention {
            spelled: "Lake Atitlan".into(),
            context: hash("c"),
            topics: Versioned::new("topics", rev, ()).unwrap(),
            gazetteer: Versioned::new("gazetteer", "g1", ()).unwrap(),
        };
        let r = rz.record(&m("t1"), Answer::Given(Resolution::Unresolved)).unwrap();
        assert!(store(&r).into_current(&rz, &m("t1")).is_ok());
        assert!(matches!(store(&r).into_current(&rz, &m("t2")), Err(Rejection::BasisChanged { .. })));
        let read_back = store(&r);
        let topics_rev = read_back.basis().states().iter().find(|s| s.name() == "topics").map(|s| s.version());
        assert_eq!(topics_rev, Some("t1"), "the row says which topics revision it read");
        assert!(read_back.basis().states().iter().any(|s| s.name() == "topics" && s.path() == "topics"), "and which field of the question held it");

        // Belongs: a changed subject meaning re-asks
        let bl = belongs_judge("Does it belong?");
        let bq = |rev: &str| BelongsQ { subject: "topic-9".into(), subject_meaning: Versioned::new("topic-meaning", rev, ()).unwrap(), sentence: hash("s") };
        let v = bl.record(&bq("m1"), Answer::Given(true)).unwrap();
        assert!(matches!(store(&v).into_current(&bl, &bq("m2")), Err(Rejection::BasisChanged { .. })));
        // four prompts, four attestors
        assert_ne!(belongs_judge("p").id(), same_judge("p").id());

        // Dead: too long is a prior answer the judge rests on
        let f = fits("1");
        let case = |limit_tokens| Case { digest: hash("case"), tokens: 200_000, limit_tokens };
        assert_eq!(f.ask(&case(100_000)).unwrap().answer(), &Answer::Given(Fits::TooLong { tokens: 200_000 }));
        assert_eq!(f.ask(&case(300_000)).unwrap().answer(), &Answer::Given(Fits::Yes));
        let _ = target_judge("t");
    }
}

// =======================================================================================
// places
// =======================================================================================
mod places {
    use super::*;

    // lookup (+ offer + hop): a vendor answer. Was: "re-askable but never re-asked", the vendor stored as a note.
    // Now the API version is the attestor's identity and the vendor's DATA vintage is state the answer rests on, so
    // a new dump re-asks without anyone writing a detector. Bounding box is integer micro-degrees: no floats in a key.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Hit {
        pub(crate) gazetteer_id: String,
        pub(crate) name: String,
        pub(crate) level: String,
        pub(crate) chain: Vec<String>,
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct LookupAnswer {
        pub(crate) hits: Vec<Hit>,
    }
    #[derive(Clone, Copy, Encode)]
    pub(crate) struct Bbox {
        pub(crate) west: i64,
        pub(crate) south: i64,
        pub(crate) east: i64,
        pub(crate) north: i64,
    }
    #[derive(Question, Clone)]
    #[question(kind = "places.ask.v1", output = LookupAnswer)]
    pub(crate) struct Ask {
        pub(crate) provider: String,
        pub(crate) shape: String,
        pub(crate) folded: String,
        pub(crate) country: Option<String>,
        pub(crate) bbox: Option<Bbox>,
        #[question(state)]
        pub(crate) vendor: Versioned<()>,
    }
    pub(crate) type Lookup = Attestation<Ask, LookupAnswer>;
    pub(crate) fn geocoder(api_version: &str) -> Told<Ask, LookupAnswer> {
        must(Attestor::service(CRATE, "mapbox-geocode", api_version))
    }
    pub(crate) fn ask(folded: &str, country: Option<&str>, bbox: Option<Bbox>, vintage: &str) -> Ask {
        Ask {
            provider: "mapbox".into(),
            shape: "place".into(),
            folded: folded.into(),
            country: country.map(String::from),
            bbox,
            vendor: Versioned::new("vendor-data", vintage, ()).unwrap(),
        }
    }

    // containment: the union of chains seen across lookups. It rests on the lookups that justified it, so
    // forgetting a bad lookup makes every edge it justified BasisChanged instead of surviving it.
    // (lookup_charge is a DID record, the paid_ref join to the ledger: the ledger's. The QuestionId is its key.)
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Contained {
        pub(crate) via_gazetteer_id: String,
    }
    #[derive(Question)]
    #[question(kind = "places.containment.v1", output = Contained)]
    pub(crate) struct Edge {
        pub(crate) child: String,
        pub(crate) parent: String,
        // [evidence] the lookups that justified an edge are whichever ones the union saw; nothing else in the question
        // names them, so the question does: which lookups were consulted is part of its id.
        pub(crate) consulted: Vec<Ask>,
        #[question(upstream, about = self.consulted.clone())]
        pub(crate) justified_by: Vec<Lookup>,
    }
    pub(crate) fn containment() -> Func<Edge, Contained> {
        must(Function::new(CRATE, "containment-union", "1", |e| Answer::Given(Contained { via_gazetteer_id: e.child.clone() })))
    }

    pub(crate) fn demo() {
        let g1 = geocoder("v6");
        let bbox = Bbox { west: -91_300_000, south: 14_600_000, east: -91_000_000, north: 14_900_000 };
        let hit = Hit { gazetteer_id: "g:1".into(), name: "Panajachel".into(), level: "town".into(), chain: vec!["g:0".into()] };
        let l = g1.record(&ask("panajachel", Some("gt"), Some(bbox), "2026-09"), Answer::Given(LookupAnswer { hits: vec![hit] })).unwrap();
        assert!(store(&l).into_current(&g1, &ask("panajachel", Some("gt"), Some(bbox), "2026-09")).is_ok());
        assert!(matches!(store(&l).into_current(&g1, &ask("panajachel", Some("gt"), Some(bbox), "2026-10")), Err(Rejection::BasisChanged { .. })), "new vendor data re-asks");
        assert!(matches!(store(&l).into_current(&geocoder("v7"), &ask("panajachel", Some("gt"), Some(bbox), "2026-09")), Err(Rejection::AttestorChanged(_))), "new API version re-asks");

        assert_eq!(row_key(&g1, &ask("panajachel", Some("gt"), Some(bbox), "2026-09")), Ok((*l.question(), *l.attestor())), "the lookup key is the pair the row carries");

        let c = containment();
        let edge = |js: Vec<Lookup>| Edge {
            child: "g:1".into(),
            parent: "g:0".into(),
            consulted: js.iter().map(|_| ask("panajachel", Some("gt"), Some(bbox), "2026-09")).collect(),
            justified_by: js,
        };
        let row = store(&c.ask(&edge(vec![l.clone()])).unwrap());
        // [evidence] this was BasisChanged on the same question; the lookup is named in the question now, so forgetting it
        // is another question and the old row is not about it
        assert!(matches!(row.into_current(&c, &edge(vec![])), Err(Rejection::DifferentQuestion(_))), "forgetting the lookup is another question");
        let unnamed = Edge { child: "g:1".into(), parent: "g:0".into(), consulted: vec![ask("elsewhere", None, None, "2026-09")], justified_by: vec![l.clone()] };
        assert!(QuestionId::from_question(&unnamed).is_err(), "Edge.justified_by: a lookup of a place the edge does not name");
    }
}

// =======================================================================================
// shapes
// =======================================================================================
mod shapes {
    use super::*;

    // layout: a HYPOTHESIS about a form, learned from a sample. It is an answer about the sample (exact question:
    // the set of sample digests) by a model attestor. The re-test on every later page is a SEPARATE answer that
    // rests on the layout, so "answer about exact questions" and "hypothesis re-tested on use" are two rows, not one.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Layout {
        pub(crate) selectors: BTreeMap<String, String>,
    }
    #[derive(Question, Clone)]
    #[question(kind = "shapes.learn.v1", output = Layout)]
    pub(crate) struct Learn {
        pub(crate) site: String,
        pub(crate) form: String,
        pub(crate) samples: BTreeSet<Hash>,
    }
    pub(crate) type LearnedLayout = Attestation<Learn, Layout>;
    pub(crate) fn learner(prompt: &'static str) -> Told<Learn, Layout> {
        must(Attestor::model(CRATE, ModelConfig { name: "layout-learner", model: "learner-model-2026-06-01", prompt, schema: r#"{"selectors":{}}"#, prompt_digest: "d", parameters: T0 }))
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Applied {
        pub(crate) ok: bool,
        pub(crate) failed_check: Option<String>,
    }
    #[derive(Question)]
    #[question(kind = "shapes.apply.v1", output = Applied)]
    pub(crate) struct Apply {
        // [named] the question did not say which learning the layout came from: any layout would do. Now it does.
        pub(crate) learned_from: Learn,
        #[question(upstream, about = self.learned_from)]
        pub(crate) layout: LearnedLayout,
        pub(crate) page: Hash,
    }
    /// The eight code checks are a function with a revision (they were "fingerprint columns": stored, not keyed).
    pub(crate) fn checks(rev: &str) -> Func<Apply, Applied> {
        must(Function::new(CRATE, "layout-checks", rev, |_| Answer::Given(Applied { ok: true, failed_check: None })))
    }

    // alias (site, form') -> layout: an automatic answer about another answer's applicability. It rests on that
    // layout, so retiring or re-learning the target is visible to the alias.
    #[derive(Question)]
    #[question(kind = "shapes.alias.v1", output = bool)]
    pub(crate) struct AliasQ {
        pub(crate) site: String,
        pub(crate) form_prime: String,
        // [named] as in `Apply`
        pub(crate) learned_from: Learn,
        #[question(upstream, about = self.learned_from)]
        pub(crate) layout: LearnedLayout,
    }
    pub(crate) fn alias_check(rev: &str) -> Func<AliasQ, bool> {
        must(Function::new(CRATE, "alias-try-and-check", rev, |_| Answer::Given(true)))
    }

    // refusal: a model verdict with a clock on it. The clock is the user's (`Row.until`); the verdict is an answer.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Refusal {
        BarredSignIn,
        BarredPaywall,
        NeedsRendered,
        NothingToMap,
        TooBigToShow,
        GaveUp,
    }
    #[derive(Question)]
    #[question(kind = "shapes.markup.v1", output = Refusal)]
    pub(crate) struct Markup {
        pub(crate) site: String,
        pub(crate) form: String,
        pub(crate) digest: Hash,
    }
    pub(crate) fn barrier_judge(prompt: &'static str) -> Told<Markup, Refusal> {
        must(Attestor::model(CRATE, ModelConfig { name: "barrier", model: "learner-model-2026-06-01", prompt, schema: r#"{"refusal":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }
    // head pointer, learn_log, applied_day: derived / work / telemetry. They stay out (see BELONGS_TO_THE_USER).

    pub(crate) fn demo() {
        let l = learner("Learn a layout.");
        let sample = Learn { site: "s".into(), form: "f".into(), samples: [hash("p1"), hash("p2")].into() };
        let same_sample_reordered = Learn { site: "s".into(), form: "f".into(), samples: [hash("p2"), hash("p1"), hash("p1")].into_iter().collect() };
        let layout = l.record(&sample, Answer::Given(Layout { selectors: BTreeMap::from([("title".into(), "h1".into())]) })).unwrap();
        assert!(store(&layout).into_current(&l, &same_sample_reordered).is_ok());

        let ck = checks("1");
        let page = Apply { learned_from: sample.clone(), layout: layout.clone(), page: hash("page-9") };
        let applied = store(&ck.ask(&page).unwrap());
        assert!(applied.clone().into_current(&ck, &page).is_ok());

        // re-learn from a new sample: the layout is a different answer, and every page check that rested on the old one moves
        let relearned = l.record(&sample, Answer::Given(Layout { selectors: BTreeMap::from([("title".into(), "h2".into())]) })).unwrap();
        let page2 = Apply { learned_from: sample.clone(), layout: relearned.clone(), page: hash("page-9") };
        // a layout learned from other samples is not the layout of this form
        let other_sample = Learn { site: "s".into(), form: "f".into(), samples: [hash("p7")].into() };
        assert!(QuestionId::from_question(&Apply { learned_from: other_sample.clone(), layout: layout.clone(), page: hash("page-9") }).is_err());
        assert!(matches!(applied.into_current(&ck, &page2), Err(Rejection::BasisChanged { .. })));
        // check code bumped: stale
        assert_ne!(checks("1").id(), checks("2").id());

        // alias follows its target
        let al = alias_check("1");
        let q = AliasQ { site: "s".into(), form_prime: "f2".into(), learned_from: sample.clone(), layout: layout.clone() };
        assert!(QuestionId::from_question(&AliasQ { site: "s".into(), form_prime: "f2".into(), learned_from: other_sample.clone(), layout: layout.clone() }).is_err(), "AliasQ.layout");
        let row = store(&al.ask(&q).unwrap());
        let q2 = AliasQ { site: "s".into(), form_prime: "f2".into(), learned_from: sample.clone(), layout: relearned.clone() };
        assert!(matches!(row.into_current(&al, &q2), Err(Rejection::BasisChanged { .. })));

        // refusal with a clock, and an early retire by an operator
        let bj = barrier_judge("Is it barred?");
        let m = Markup { site: "s".into(), form: "f".into(), digest: hash("m") };
        let r = bj.record(&m, Answer::Given(Refusal::BarredPaywall)).unwrap();
        let row = Row { stored: store(&r), until: Some(1_000) };
        assert!(row.current(&bj, &m, 999).is_ok());
        let row = Row { stored: store(&r), until: Some(1_000) };
        let Err(NotCurrent::Expired(held)) = row.current(&bj, &m, 1_000) else { panic!("an expired row is expired, not re-asked") };
        assert!(matches!(held.unverified(), Answer::Given(Refusal::BarredPaywall)), "an expired row can still be shown while it is re-asked");
        let elsewhere = Markup { site: "s".into(), form: "f".into(), digest: hash("another page") };
        let row = Row { stored: store(&r), until: Some(1_000) };
        assert!(matches!(row.current(&bj, &elsewhere, 0), Err(NotCurrent::Rejected(Rejection::DifferentQuestion(_)))), "an unexpired row is still about one question only");
        let retire = must(Attestor::<Withdraw<Markup, Refusal>, Withdrawn>::human(CRATE, "operator:pseudonym-7", "operator-guide-2026-09"));
        retire.record(&Withdraw::of(&r), Answer::Given(Withdrawn { because: "site fixed".into() })).unwrap();
    }
}

// =======================================================================================
// search
// =======================================================================================
mod search {
    use super::*;

    // policy + reading: the attestor was a NOTE (`ask` column, PK = search only), so a prompt change never re-asked.
    // Now the attestor is in the key: a stored row is a `Stored`, and it cannot be used until it is checked against
    // today's attestor. "Pinned for life", if anyone wants it, is a Function with version "forever" written on purpose.
    #[derive(Question)]
    #[question(kind = "search.text.v1", output = Policy)]
    pub(crate) struct SearchText(pub(crate) String);
    // The same words read for meaning are a second question: a question names its answer type.
    #[derive(Question)]
    #[question(kind = "search.read-text.v1", output = Reading)]
    pub(crate) struct ReadText(pub(crate) String);
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Policy {
        Allowed,
        Refused,
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Reading {
        pub(crate) read_as: String,
        pub(crate) parts: Vec<(u64, u64)>, // byte spans into the text, which is the question, so they cannot drift from it
        pub(crate) langs: Vec<String>,
        pub(crate) doubt: Option<String>,
    }
    pub(crate) fn screen(prompt: &'static str) -> Told<SearchText, Policy> {
        must(Attestor::model(CRATE, ModelConfig { name: "screen", model: "screen-model-2026-06-01", prompt, schema: r#"{"policy":"allowed|refused"}"#, prompt_digest: "d", parameters: T0 }))
    }
    pub(crate) fn reader(prompt: &'static str) -> Told<ReadText, Reading> {
        must(Attestor::model(CRATE, ModelConfig { name: "reading", model: "read-model-2026-06-01", prompt, schema: r#"{"read_as":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }

    // area: was an event log mixing a vendor answer, a person's pick and WAITING-for-a-person. Now:
    //  * the person's pick is a Human answer;
    //  * `area` is a Function of (place words, the lookup, the pick if any), resting on both, and it READS them
    //    through the attestations it rests on, so what it reads and what the basis records cannot differ;
    //  * "needs_choice" is a typed answer of that function, not an absence. When the pick arrives the stored area is
    //    BasisChanged and is re-derived: "latest event by seq" becomes "the row whose basis is current".
    // area_shown (what WE showed back) is a SHOWN record, not an answer: out.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Area {
        Unscoped,
        Within(String),
        NeedsChoice(Vec<String>),
        NeedsRewording,
        Unresolved,
    }
    #[derive(Question)]
    #[question(kind = "search.pick.v1", output = String)]
    pub(crate) struct Pick {
        pub(crate) words: String,
    }
    pub(crate) fn picker(guidelines: &str) -> Told<Pick, String> {
        must(Attestor::human(CRATE, "person:asker", guidelines))
    }
    #[derive(Question, Clone)]
    #[question(kind = "search.place-words.v1", output = Area)]
    pub(crate) struct PlaceWords {
        pub(crate) words: String,
        // [named] which lookup the words were sent through was nowhere in the question
        pub(crate) looked_up: places::Ask,
        #[question(upstream, about = self.looked_up)]
        pub(crate) lookup: Option<Attestation<places::Ask, places::LookupAnswer>>,
        // [clean] the person's pick is about the very words the question holds
        #[question(upstream, about = Pick { words: self.words.clone() })]
        pub(crate) pick: Option<Attestation<Pick, String>>,
    }
    pub(crate) type AreaAnswer = Attestation<PlaceWords, Area>;
    pub(crate) fn area_rules(rev: &str) -> Func<PlaceWords, Area> {
        must(Function::new(CRATE, "area-from-lookup-and-pick", rev, |p| {
            let candidates: Vec<String> = match p.lookup.as_ref().and_then(|l| l.given()) {
                Some(l) => l.hits.iter().map(|h| h.name.clone()).collect(),
                None => Vec::new(),
            };
            let picked = p.pick.as_ref().and_then(|a| a.given());
            Answer::Given(match (picked, candidates.len()) {
                (Some(x), _) => Area::Within(x.clone()),
                (None, 0) => Area::Unresolved,
                (None, 1) => Area::Within(candidates[0].clone()),
                (None, _) => Area::NeedsChoice(candidates),
            })
        }))
    }

    // finding: a judge ask in the key (already clean), and `fit` is no longer a frozen copy: the finding rests on
    // the area answer it read, so `held_outside` stops being permanent when the place later resolves.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Fate {
        Kept { cited: (u64, u64) },
        NoPart,
        HeldOutside,
    }
    #[derive(Question)]
    #[question(kind = "search.leaf.v1", output = Fate)]
    pub(crate) struct Leaf {
        pub(crate) search: String,
        pub(crate) leaf: Hash,
        // [named] the area answer is about one PlaceWords question: `PlaceWords::named(words, looked_up)` names it without
        // the lookup and the pick it rests on
        pub(crate) words: String,
        pub(crate) looked_up: places::Ask,
        #[question(upstream, about = PlaceWords::named(self.words.clone(), self.looked_up.clone()))]
        pub(crate) area: AreaAnswer,
    }
    pub(crate) fn finding_judge(ask: &'static str) -> Told<Leaf, Fate> {
        must(Attestor::model(CRATE, ModelConfig { name: "finding", model: "judge-model-2026-06-01", prompt: ask, schema: r#"{"fate":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }
    // search.search / seed / round / lead / pass / not_arrived / look / unjudged / kept_from / filing_event are
    // ASKED, WORK, OBSERVED or SHOWN: not answers, not here.

    pub(crate) fn demo() {
        let s1 = screen("Is this allowed?");
        let s2 = screen("Is this allowed? (tightened)");
        let text = SearchText("wildfire shelters near Altadena".into());
        let p = store(&s1.record(&text, Answer::Given(Policy::Allowed)).unwrap());
        assert!(matches!(p.clone().into_current(&s2, &text), Err(Rejection::AttestorChanged(_))), "a prompt change now re-asks");
        let Err(Rejection::AttestorChanged(old)) = p.into_current(&s2, &text) else { unreachable!() };
        assert!(matches!(old.unverified(), Answer::Given(Policy::Allowed)), "the old answer can still be shown while re-asking");
        let _ = reader("Read it.");

        // area: needs_choice, then the person picks
        let ar = area_rules("1");
        let hit = |name: &str| places::Hit { gazetteer_id: format!("g:{name}"), name: name.into(), level: "state".into(), chain: vec![] };
        let springfield = || places::ask("springfield", None, None, "2026-09");
        let lk = places::geocoder("v6")
            .record(&springfield(), Answer::Given(places::LookupAnswer { hits: vec![hit("IL"), hit("MA")] }))
            .unwrap();
        let words = |w: &str, lookup: Option<Attestation<places::Ask, places::LookupAnswer>>, pick: Option<Attestation<Pick, String>>| PlaceWords {
            words: w.into(),
            looked_up: springfield(),
            lookup,
            pick,
        };
        let waiting = words("Springfield", Some(lk.clone()), None);
        let needs = ar.ask(&waiting).unwrap();
        assert_eq!(needs.answer(), &Answer::Given(Area::NeedsChoice(vec!["IL".into(), "MA".into()])));
        let pick = picker("pick-v1").record(&Pick { words: "Springfield".into() }, Answer::Given("IL".into())).unwrap();
        let chosen = words("Springfield", Some(lk.clone()), Some(pick.clone()));
        assert!(matches!(store(&needs).into_current(&ar, &chosen), Err(Rejection::BasisChanged { .. })));
        let within = ar.ask(&chosen).unwrap();
        assert_eq!(within.answer(), &Answer::Given(Area::Within("IL".into())));
        // a pick of other words, or a lookup of another place, cannot be held by these words
        let other_pick = picker("pick-v1").record(&Pick { words: "Paris".into() }, Answer::Given("TX".into())).unwrap();
        assert!(QuestionId::from_question(&words("Springfield", Some(lk.clone()), Some(other_pick))).is_err(), "was served as current: a pick made for other words");
        let paris_lookup = places::geocoder("v6").record(&places::ask("paris", None, None, "2026-09"), Answer::Given(places::LookupAnswer { hits: vec![] })).unwrap();
        assert!(QuestionId::from_question(&words("Springfield", Some(paris_lookup), None)).is_err());

        // finding: held_outside is not permanent
        let fj = finding_judge("Judge the leaf.");
        let leaf = |place: &PlaceWords, a: &Attestation<PlaceWords, Area>| Leaf { search: "s1".into(), leaf: hash("leaf"), words: place.words.clone(), looked_up: place.looked_up.clone(), area: a.clone() };
        let unrelated = ar.ask(&words("x", None, None)).unwrap();
        assert!(QuestionId::from_question(&leaf(&waiting, &unrelated)).is_err(), "Leaf.area: the area of other words");
        let f = store(&fj.record(&leaf(&waiting, &needs), Answer::Given(Fate::HeldOutside)).unwrap());
        assert!(f.clone().into_current(&fj, &leaf(&waiting, &needs)).is_ok());
        assert!(matches!(f.into_current(&fj, &leaf(&chosen, &within)), Err(Rejection::BasisChanged { .. })));
    }
}

// =======================================================================================
// folders
// =======================================================================================
mod folders {
    use super::*;

    // pin: the embedder is per row (see corpus). scope: ASKED/entity, out. root: derived (union-find), out. event: audit, out.
    // statement_vector: the one vector table that already keyed on the attestor: same shape as corpus::embedder.

    // verdict: a CASCADE. Two stages, each its own attestor with its own stored rows:
    //   probe (cheap, calibrated)  -> Yes | No | Unsure   (Unsure is an answer and IS stored: it is no longer re-paid)
    //   slow  (dear, only on Unsure), about the same pair and resting on the probe row it followed.
    // Bumping the slow ask stales only slow rows; the probe's rows stay current. `Composed` is the one-id handle for
    // "the verdict attestor" when a single row is wanted: it changes when either part does.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Probe {
        Yes,
        No,
        Unsure,
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct SameThing {
        pub(crate) yes: bool,
        pub(crate) because: String,
        pub(crate) relation: Option<String>,
    }
    #[derive(Question, Clone)]
    #[question(kind = "folders.pair.v1", output = Probe)]
    pub(crate) struct PairQ {
        pub(crate) statement: Hash,
        pub(crate) pile: String,
    }
    pub(crate) type ProbeAnswer = Attestation<PairQ, Probe>;
    /// The slow stage asks about the same pair the probe answered, and says so: a slow ask about pair B cannot rest on
    /// the probe's answer about pair A, however the struct was built. [clean] the pair was already a field.
    #[derive(Question, Clone)]
    #[question(kind = "folders.slow-pair.v1", output = SameThing)]
    pub(crate) struct SlowQ {
        pub(crate) pair: PairQ,
        #[question(upstream, about = self.pair)]
        pub(crate) probe: ProbeAnswer,
    }
    pub(crate) type SlowAnswer = Attestation<SlowQ, SameThing>;
    pub(crate) fn probe(prompt: &'static str, calibration_measured_on: &str) -> Told<PairQ, Probe> {
        // the calibrated cut is part of the probe's identity: a re-measured cut is a different probe
        must(Attestor::model(CRATE, ModelConfig {
            name: "probe",
            model: "probe-model-2026-06-01",
            prompt,
            schema: r#"{"probe":"yes|no|unsure"}"#,
            prompt_digest: "d", parameters: &[("temperature", "0"), ("cut_measured_on", calibration_measured_on)],
        }))
    }
    pub(crate) fn slow(prompt: &'static str) -> Told<SlowQ, SameThing> {
        must(Attestor::model(CRATE, ModelConfig { name: "slow", model: "slow-model-2026-06-01", prompt, schema: r#"{"yes":"bool"}"#, prompt_digest: "d", parameters: T0 }))
    }

    // pile: identity was arrival-order dependent. Now that dependence is written down: a placement rests on the piles
    // that existed when it was made. Whether a new pile should disturb an old placement is the user's policy
    // ("birth frozen"): ignore BasisChanged on founding rows, and the choice is visible in code, not hidden in a trigger.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Placement {
        Founded,
        Joined(String),
    }
    #[derive(Question, Clone)]
    #[question(kind = "folders.link.v1", output = bool)]
    pub(crate) struct Link {
        pub(crate) scope: String,
        pub(crate) pair: BTreeSet<String>,
    }
    pub(crate) fn linker(labeller: &str, guidelines: &str) -> Told<Link, bool> {
        must(Attestor::human(CRATE, labeller, guidelines))
    }
    #[derive(Question)]
    #[question(kind = "folders.arrival.v1", output = Placement)]
    pub(crate) struct Arrival {
        pub(crate) statement: Hash,
        // [evidence] "the piles that existed" is whatever was there; nothing else names them, so the question does
        pub(crate) piles: Vec<Link>,
        #[question(upstream, about = self.piles.clone())]
        pub(crate) piles_then: Vec<Attestation<Link, bool>>,
    }

    // member: stored the shortlist it saw inside the answer (evidence jsonb). Now it rests on the verdict and the
    // shortlist's own rows, and the evidence is those rows.
    #[derive(Question)]
    #[question(kind = "folders.seat.v1", output = String)]
    pub(crate) struct Seat {
        pub(crate) scope: String,
        pub(crate) leaf: Hash,
        // [named] the verdict is about one slow question (which pair, in which pile): `SlowQ::named(pair)` names it
        // without the probe it rests on
        pub(crate) pair: PairQ,
        #[question(upstream, about = SlowQ::named(self.pair.clone()))]
        pub(crate) verdict: SlowAnswer,
        // [evidence] the shortlist is whichever piles were close; the question names the pairs it was shown
        pub(crate) shortlist_of: Vec<PairQ>,
        #[question(upstream, about = self.shortlist_of.clone())]
        pub(crate) shortlist: Vec<ProbeAnswer>,
    }
    pub(crate) fn seating(rev: &str) -> Func<Seat, String> {
        must(Function::new(CRATE, "seating", rev, |_| Answer::Given("pile-1".into())))
    }

    // refusal / link: people. The actor is the Human attestor's labeller (readable through the registry row, not
    // lost in a hash). A refusal is an answer about the exact (leaf, pile) it was made on; "applied at the pile's
    // CURRENT root" is a read-time derivation over root, never stored. unlink = a Withdraw of the link.
    #[derive(Question)]
    #[question(kind = "folders.refused-seat.v1", output = bool)]
    pub(crate) struct RefusedSeat {
        pub(crate) scope: String,
        pub(crate) leaf: Hash,
        pub(crate) pile: String,
    }

    pub(crate) fn demo() {
        let q = || PairQ { statement: hash("st"), pile: "pile-1".into() };
        let p1 = probe("Same thing?", "2026-09-20");
        let s1 = slow("Think hard.");
        let s2 = slow("Think harder.");

        // the probe says Unsure and that is STORED
        let pr = p1.record(&q(), Answer::Given(Probe::Unsure)).unwrap();
        let sq = || SlowQ { pair: q(), probe: pr.clone() };
        let sr = s1.record(&sq(), Answer::Given(SameThing { yes: true, because: "same fire".into(), relation: None })).unwrap();
        // a slow ask about a different pair cannot rest on that probe
        let other_pair = PairQ { statement: hash("other"), pile: "pile-1".into() };
        assert!(QuestionId::from_question(&SlowQ { pair: other_pair.clone(), probe: pr.clone() }).is_err(), "the probe answered another pair");
        assert!(s1.record(&SlowQ { pair: other_pair, probe: pr.clone() }, Answer::Given(SameThing { yes: true, because: "x".into(), relation: None })).is_err(), "and nothing is paid for or stored");

        // the slow ask changes: only the slow row is stale; the probe row is still current (not re-paid)
        assert!(store(&pr).into_current(&p1, &q()).is_ok());
        assert!(matches!(store(&sr).into_current(&s2, &sq()), Err(Rejection::AttestorChanged(_))));
        // and a re-measured calibration is a different probe
        assert_ne!(p1.id(), probe("Same thing?", "2026-10-01").id());
        // the cascade is a chain, not a bundle of ids: the slow row rests on the probe row it was asked after, so a probe
        // drawn again with another answer moves it
        let pr2 = p1.record(&q(), Answer::Given(Probe::Yes)).unwrap();
        assert!(matches!(store(&sr).into_current(&s1, &SlowQ { pair: q(), probe: pr2.clone() }), Err(Rejection::BasisChanged { .. })));

        // placement rests on the piles that existed
        let pl = must(Attestor::<Arrival, Placement>::service(CRATE, "placement", "1"));
        let pile_a = linker("p", "g").record(&Link { scope: "s".into(), pair: BTreeSet::from(["a".into(), "b".into()]) }, Answer::Given(true)).unwrap();
        let arrival = |ps: Vec<Attestation<Link, bool>>| Arrival { statement: hash("st"), piles: ps.iter().map(|_| Link { scope: "s".into(), pair: BTreeSet::from(["a".into(), "b".into()]) }).collect(), piles_then: ps };
        let placed = store(&pl.record(&arrival(vec![]), Answer::Given(Placement::Founded)).unwrap());
        // arrival order is visible: with one more pile around, the stored placement is not about the question any more.
        // [evidence] it used to be BasisChanged on one question; the piles are named in the question now, so a pile more is a question more
        let r = placed.into_current(&pl, &arrival(vec![pile_a.clone()]));
        // ...and "birth frozen" is the caller's explicit choice, in code:
        let kept = match r {
            Err(Rejection::DifferentQuestion(_)) => r.unwrap_err().stored().clone(),
            _ => unreachable!(),
        };
        assert_eq!(kept.unverified(), &Answer::Given(Placement::Founded));

        // Arrival.piles_then, Seat.verdict, Seat.shortlist: an answer about the wrong thing
        assert!(QuestionId::from_question(&Arrival { statement: hash("st"), piles: vec![], piles_then: vec![pile_a.clone()] }).is_err());
        let q_other = || PairQ { statement: hash("other"), pile: "pile-2".into() };
        let pr_other = p1.record(&q_other(), Answer::Given(Probe::Yes)).unwrap();
        let sr_other = s1.record(&SlowQ { pair: q_other(), probe: pr_other.clone() }, Answer::Given(SameThing { yes: false, because: "x".into(), relation: None })).unwrap();
        let st0 = Seat { scope: "s".into(), leaf: hash("leaf"), pair: q(), verdict: sr_other, shortlist_of: vec![], shortlist: vec![] };
        assert!(QuestionId::from_question(&st0).is_err(), "Seat.verdict: the slow verdict of another pair");
        let st1 = Seat { scope: "s".into(), leaf: hash("leaf"), pair: q(), verdict: sr.clone(), shortlist_of: vec![q()], shortlist: vec![pr_other] };
        assert!(QuestionId::from_question(&st1).is_err(), "Seat.shortlist: the probe of another pair");

        // member: evidence is the basis
        let st = seating("1");
        let seat = |sh: Vec<ProbeAnswer>| Seat { scope: "s".into(), leaf: hash("leaf"), pair: q(), verdict: sr.clone(), shortlist_of: sh.iter().map(|_| q()).collect(), shortlist: sh };
        let made = st.ask(&seat(vec![pr.clone()])).unwrap();
        let m = store(&made);
        assert_eq!(m.basis().upstreams().len(), 2, "the verdict and the shortlist: the probe the verdict rests on is not on this basis");
        assert!(made.basis().rests_on(&sr) && made.basis().rests_on(&pr), "the evidence is those rows");
        let evidence: Vec<_> = m.basis().upstreams().iter().map(|l| (*l.question(), l.role().name().to_owned())).collect();
        assert!(evidence.contains(&(*pr.question(), "probe".to_owned())), "each piece of evidence names its question and the role that answered");
        let paths: Vec<_> = m.basis().upstreams().iter().map(|l| l.path().to_owned()).collect();
        assert!(paths.iter().any(|p| p == "verdict") && paths.iter().any(|p| p.starts_with("shortlist[")), "and the field that held it, an index for a list: {paths:?}");
        assert!(matches!(m.into_current(&st, &seat(vec![])), Err(Rejection::DifferentQuestion(_))), "[evidence] the shortlist is named in the question: a shorter one is another question");

        // link is a set; unlink is a withdrawal by a person
        let lk = linker("person:p1", "linking-v1");
        let link = |a: &str, b: &str| Link { scope: "s".into(), pair: BTreeSet::from([a.into(), b.into()]) };
        let l = lk.record(&link("x", "y"), Answer::Given(true)).unwrap();
        assert!(store(&l).into_current(&lk, &link("y", "x")).is_ok());
        let _ = must(Attestor::<RefusedSeat, bool>::human(CRATE, "person:p1", "linking-v1"));
    }
}

// =======================================================================================
// acquisition
// =======================================================================================
mod acquisition {
    use super::*;

    // standing: an answer over an event history that GROWS, by rules passed per call and never versioned.
    // Honest shape: a function over the history it read and the rules it applied, both outside state at a version.
    // The history travels with its version (`Versioned<u64>`: wins, as of event N) and the rules file with its content
    // hash, so the function cannot read either without the version being on the record. It is derivable on every
    // read, so the recommendation is to NOT store it; if it is stored (to index `next_due_at`), this is what makes it
    // checkable.
    // standing_change is an audit log: out.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Standing {
        Nominee,
        Listed { tier: u64 },
        Dropped { why: String },
    }
    #[derive(Question)]
    #[question(kind = "acquisition.source.v1", output = Standing)]
    pub(crate) struct Source {
        pub(crate) home_key: String,
        #[question(state)]
        pub(crate) history: Versioned<u64>,
        #[question(state)]
        pub(crate) rules: Versioned<u64>,
    }
    pub(crate) fn source(home_key: &str, events_through_seq: u64, wins: u64, rules_file_contents: &str) -> Source {
        // the rules file is outside state: its content hash is the label, the wins needed is the value read
        let wins_needed = rules_file_contents.trim().strip_prefix("tier1_after_").and_then(|r| r.strip_suffix("_wins")).map_or(u64::MAX, |n| n.parse().unwrap_or(u64::MAX));
        Source {
            home_key: home_key.into(),
            history: Versioned::new("events-through-seq", events_through_seq.to_string(), wins).unwrap(),
            rules: Versioned::new("standing-rules-file", hex(&hash(rules_file_contents)), wins_needed).unwrap(),
        }
    }
    pub(crate) fn standing_rules() -> Func<Source, Standing> {
        must(Function::new(CRATE, "standing-rules", "1", |s| {
            Answer::Given(if s.history.value() >= s.rules.value() { Standing::Listed { tier: 1 } } else { Standing::Nominee })
        }))
    }

    // evidence: mixed attestors in one table with no attestor column. Two attestors, one question, and the attestor id
    // is the key, so the column is not needed; WHAT kind each is, is the registry row's `kind`, never read off an id.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Evidence {
        pub(crate) independence: String,
        pub(crate) nearness: String,
    }
    #[derive(Question)]
    #[question(kind = "acquisition.ground.v1", output = Evidence)]
    pub(crate) struct Ground {
        pub(crate) source: String,
        pub(crate) ground: String,
        #[question(state)]
        pub(crate) linker_knowledge: Versioned<()>,
    }
    pub(crate) fn ground(k: &str) -> Ground {
        Ground { source: "s".into(), ground: "g".into(), linker_knowledge: Versioned::new("linker-knowledge", k, ()).unwrap() }
    }
    pub(crate) fn nominator() -> Told<Ground, Evidence> {
        must(Attestor::human(CRATE, "person:nominator-3", "nominating-v1"))
    }
    pub(crate) fn linker(rev: &str) -> Func<Ground, Evidence> {
        must(Function::new(CRATE, "linker", rev, |_| Answer::Given(Evidence { independence: "unknown".into(), nearness: "near".into() })))
    }
    // list/source (nominated), follow/visit, item: ASKED / WORK / SEEN. Out.

    pub(crate) fn demo() {
        let r = standing_rules();
        let (three, two) = ("tier1_after_3_wins", "tier1_after_2_wins");
        let row = store(&r.ask(&source("h", 10, 3, three)).unwrap());
        assert!(row.clone().into_current(&r, &source("h", 10, 3, three)).is_ok());
        assert!(matches!(row.clone().into_current(&r, &source("h", 11, 3, three)), Err(Rejection::BasisChanged { .. })), "new history re-derives");
        assert!(matches!(row.into_current(&r, &source("h", 10, 3, two)), Err(Rejection::BasisChanged { .. })), "an edited rules file is a new basis, read and on the record");

        let by_code = linker("1").ask(&ground("unknown")).unwrap();
        let by_person = nominator().record(&ground("unknown"), Answer::Given(Evidence { independence: "high".into(), nearness: "near".into() })).unwrap();
        assert_ne!(by_code.attestor(), by_person.attestor(), "two attestors, one question: two rows, told apart by the pair key");
        assert!(matches!(store(&by_code).into_current(&linker("1"), &ground("known")), Err(Rejection::BasisChanged { .. })), "unknown -> known upgrade re-derives");
    }
}

// =======================================================================================
// ai-client, config, budget (the answers inside them)
// =======================================================================================
mod ai_client {
    use super::*;

    // Fingerprint (prompt sha, schema sha, model, role, effort) + served version: this IS `Attestor::model`.
    // Consumers store the AttestorId (and one registry row) instead of columns, or nothing.
    // The served version is learned only AFTER a call, and the id is fixed before it. So: pin the concrete version
    // in the identity, and when the provider reports a different one, record nothing and say why (the call's own error).
    #[derive(Question)]
    #[question(kind = "ai-client.prompt.v1", output = String)]
    pub(crate) struct Prompt(pub(crate) String);
    // The same prompt text scored by a service is another question: a question names its answer type.
    #[derive(Question)]
    #[question(kind = "ai-client.scored-prompt.v1", output = f64)]
    pub(crate) struct ScoredPrompt(pub(crate) String);
    /// What to send to the provider and what the identity hashes are one `const`, so they cannot drift.
    pub(crate) const PROMPT: &str = "p";
    pub(crate) fn pinned_model(model: &str) -> Told<Prompt, String> {
        must(Attestor::model(CRATE, ModelConfig { name: "provider-call", model, prompt: PROMPT, schema: "{}", prompt_digest: "d", parameters: T0 }))
    }
    /// The call's own failure, in this crate's error type: the library runs no call, so a served version that is not the pinned one is
    /// told apart from a refused answer here, before anything reaches `record`.
    #[derive(Debug)]
    pub(crate) enum ServedFailed {
        NotPinned { pinned: String, served: String },
        Refused(RecordFailed),
    }
    impl std::fmt::Display for ServedFailed {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                ServedFailed::NotPinned { pinned, served } => write!(f, "asked for {pinned}, served {served}: not recorded under the pinned identity"),
                ServedFailed::Refused(e) => e.fmt(f),
            }
        }
    }
    pub(crate) fn record_served(
        d: &Told<Prompt, String>,
        pinned: &str,
        served: &str,
        question: &Prompt,
        reply: &str,
    ) -> Result<Attestation<Prompt, String>, ServedFailed> {
        if pinned != served {
            return Err(ServedFailed::NotPinned { pinned: pinned.into(), served: served.into() });
        }
        d.record(question, Answer::Given(reply.to_string())).map_err(ServedFailed::Refused)
    }

    // Dead (garbled | refused | times_out) and pair_dead: "this question can never be answered by this layer".
    // Garbled and refused are the judge's own `Declined` answers (one fact: the two causes are not told apart). GIVING UP is an answer of
    // the retry policy (a Function) over the tries so far, resting on the fault register for that attestor: when
    // someone discovers a provider fault, the register's version for that attestor moves, the dead rows are
    // BasisChanged (revived), and the discovery is a row in the register: the record type that was missing.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum GaveUp {
        TimesOut,
    }
    #[derive(Question)]
    #[question(kind = "ai-client.dead-case.v1", output = GaveUp)]
    pub(crate) struct DeadCase {
        pub(crate) case: Hash,
        #[question(state)]
        pub(crate) faults: Versioned<()>,
    }
    pub(crate) fn dead_case(case: &str, faults: &str) -> DeadCase {
        DeadCase { case: hash(case), faults: Versioned::new("faults", faults, ()).unwrap() }
    }
    /// Asked only once the try budget is spent; before that there is nothing to decide (a requeue is WORK).
    pub(crate) fn retry_policy(budget: &str) -> Func<DeadCase, GaveUp> {
        must(Function::new(CRATE, "retry-policy", budget, |_| Answer::Given(GaveUp::TimesOut)))
    }

    /// One discovered fault: which attestor it affected, and a note. Rows of this are the "revive by cause" record.
    pub(crate) struct Fault {
        pub(crate) attestor: AttestorId,
        pub(crate) note: &'static str,
    }
    pub(crate) fn fault_version(register: &[Fault], d: &AttestorId) -> String {
        let mut mine: Vec<&str> = register.iter().filter(|f| f.attestor == *d).map(|f| f.note).collect();
        mine.sort();
        // an empty register still needs a version a state can carry
        format!("faults:{}", hex(&hash(&mine.join("\n"))))
    }

    pub(crate) fn demo() {
        let d = pinned_model("model-2026-06-01");
        let p = Prompt("hi".into());
        assert_eq!(serde_json::to_value(d.identity()).unwrap()["prompt"], PROMPT, "what is sent is what is hashed");
        assert!(record_served(&d, "model-2026-06-01", "model-2026-06-01", &p, "ok").is_ok());
        let e = record_served(&d, "model-2026-06-01", "model-2026-07-15", &p, "ok").unwrap_err();
        assert!(e.to_string().contains("served model-2026-07-15"));
        // an answer that cannot be recorded is a refusal of the answer itself: a retry loop must stop on it
        let score: Told<ScoredPrompt, f64> = must(Attestor::service(CRATE, "score", "1"));
        assert!(score.record(&ScoredPrompt("hi".into()), Answer::Given(f64::NAN)).is_err());

        // a garbled reply is the judge's own answer, stored and current like any other
        let garbled = d.record(&p, Answer::Declined { detail: "not json".into() }).unwrap();
        assert!(store(&garbled).into_current(&d, &p).is_ok(), "garbled is an answer on record, not a hole");

        // the dead row is revived by a discovered fault, not by editing the attestor
        let judge = d.id();
        let policy = retry_policy("3");
        let none = fault_version(&[], judge);
        let dead = store(&policy.ask(&dead_case("case", &none)).unwrap());
        assert!(dead.clone().into_current(&policy, &dead_case("case", &none)).is_ok());
        let register = [Fault { attestor: *judge, note: "provider truncated outputs 2026-10-01" }];
        let after = fault_version(&register, judge);
        assert!(matches!(dead.into_current(&policy, &dead_case("case", &after)), Err(Rejection::BasisChanged { .. })));
        // a fault about some other attestor revives nothing here
        let other = register_for_other(&register);
        assert_eq!(fault_version(&other, judge), fault_version(&[], judge));
    }
    fn register_for_other(r: &[Fault]) -> Vec<Fault> {
        let other = pinned_model("another-model-2026-06-01");
        r.iter().map(|f| Fault { attestor: *other.id(), note: f.note }).collect()
    }
}

mod config {
    use super::*;

    // models.toml rates: a person-given value with a basis and an expiry. The person is a Human attestor (the
    // registry row says who and under which guidelines), the expiry is the user's Row.until, and the reservation
    // that used the rate rests on the rate answer, so "which rate row priced reservation R" has an answer.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Rate {
        pub(crate) microcents_per_mtok_in: u64,
        pub(crate) microcents_per_mtok_out: u64,
    }
    #[derive(Question)]
    #[question(kind = "config.rate-key.v1", output = Rate)]
    pub(crate) struct RateKey {
        pub(crate) provider: String,
        pub(crate) model: String,
    }
    pub(crate) type RateAnswer = Attestation<RateKey, Rate>;
    pub(crate) fn rate_keeper(rate_table_rev: &str) -> Told<RateKey, Rate> {
        must(Attestor::human(CRATE, "person:rate-keeper", rate_table_rev))
    }

    // budget `listed` charge: priced by a constant in code (GEOCODE_PRICE, twilio table, door prices) with no
    // price version stored. A Function with a version, resting on the rate answer when the price comes from a rate.
    #[derive(Question)]
    #[question(kind = "budget.charge.v1", output = u64)]
    pub(crate) struct Charge {
        pub(crate) kind: String,
        pub(crate) units: u64,
        // [named] which rate the charge is priced from was not in the question
        pub(crate) rate_key: RateKey,
        #[question(upstream, about = self.rate_key)]
        pub(crate) rate: Option<RateAnswer>,
    }
    pub(crate) fn listed_price(constants_rev: &str) -> Func<Charge, u64> {
        must(Function::new(CRATE, "listed-price", constants_rev, |c| Answer::Given(c.units * 7)))
    }

    // budget.payer day cap: UPDATEd in place, so "what cap admitted reservation R" was unanswerable. The cap is a
    // person's answer; admission is a Function that READS THAT cap answer (it holds the attestation, not a copy of
    // the number), so the row says which cap it saw and the cap it used cannot differ from the one it recorded.
    #[derive(Question)]
    #[question(kind = "budget.payer.v1", output = u64)]
    pub(crate) struct Payer {
        pub(crate) id: String,
    }
    pub(crate) fn cap_setter(guidelines: &str) -> Told<Payer, u64> {
        must(Attestor::human(CRATE, "person:ops", guidelines))
    }
    #[derive(Question)]
    #[question(kind = "budget.reserve.v1", output = bool)]
    pub(crate) struct Reserve {
        pub(crate) reservation: String,
        pub(crate) amount: u64,
        // [named] the question never said whose cap: a reservation could rest on any payer's cap
        pub(crate) payer: Payer,
        #[question(upstream, about = self.payer)]
        pub(crate) cap: Attestation<Payer, u64>,
    }
    pub(crate) fn admission(rev: &str) -> Func<Reserve, bool> {
        must(Function::new(CRATE, "admit-under-cap", rev, |r| match r.cap.given() {
            Some(cap) => Answer::Given(r.amount <= *cap),
            None => Answer::Declined { detail: "no cap on record".into() },
        }))
    }

    // calibration (measured_on, cut): a person-run measurement. The probe in `folders` carries `measured_on` in its
    // identity; this is the measurement as an answer, so "which calibration was the probe running under" is a row.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Cut {
        pub(crate) permille: u64,
    }
    #[derive(Question)]
    #[question(kind = "config.calibration-probe.v1", output = Cut)]
    pub(crate) struct Probe {
        pub(crate) name: String,
    }
    pub(crate) fn calibrator(measured_on: &str) -> Told<Probe, Cut> {
        must(Attestor::human(CRATE, "person:calibrator", measured_on))
    }

    // prompt files (R72), fetch_policy.toml, StandingRules, EditorialPolicy: these ARE the attestors other tables
    // should key on. A file's content hash is its version; edit the file, and every answer that rests on it is
    // BasisChanged. A file is never asked anything, so it is outside state: a `Versioned` holding its hash.
    pub(crate) fn file_state(name: &'static str, contents: &str) -> Versioned<Hash> {
        must(Versioned::new(name, hex(&hash(contents)), hash(contents)))
    }

    pub(crate) fn demo() {
        // rate row, TTL, and the reservation that priced under it
        let rk = rate_keeper("rates-2026-09");
        let key = RateKey { provider: "p".into(), model: "m".into() };
        let rate = rk.record(&key, Answer::Given(Rate { microcents_per_mtok_in: 300, microcents_per_mtok_out: 1500 })).unwrap();
        let row = Row { stored: store(&rate), until: Some(100) };
        assert!(matches!(row.current(&rk, &key, 100), Err(NotCurrent::Expired(_))), "rates older than max age stop being current");

        let price = listed_price("2026-09");
        let c = |r: &Attestation<RateKey, Rate>| Charge { kind: "geocode".into(), units: 2, rate_key: RateKey { provider: "p".into(), model: "m".into() }, rate: Some(r.clone()) };
        let priced = store(&price.ask(&c(&rate)).unwrap());
        assert_eq!(priced.attestor(), price.id(), "the price version is on the row now");
        let rate2 = rk.record(&key, Answer::Given(Rate { microcents_per_mtok_in: 310, microcents_per_mtok_out: 1500 })).unwrap();
        assert!(matches!(priced.into_current(&price, &c(&rate2)), Err(Rejection::BasisChanged { .. })), "a corrected rate reprices");
        assert_ne!(listed_price("2026-09").id(), listed_price("2026-10").id());

        // the cap that admitted the reservation is on the row, and it is the cap that was read
        let setter = cap_setter("caps-v1");
        let cap = setter.record(&Payer { id: "w1".into() }, Answer::Given(100)).unwrap();
        let adm = admission("1");
        let r = |c: &Attestation<Payer, u64>| Reserve { reservation: "r1".into(), amount: 40, payer: Payer { id: "w1".into() }, cap: c.clone() };
        let made = adm.ask(&r(&cap)).unwrap();
        assert_eq!(made.answer(), &Answer::Given(true));
        let admitted = store(&made);
        assert!(made.basis().rests_on(&cap));
        let cap2 = setter.record(&Payer { id: "w1".into() }, Answer::Given(10)).unwrap();
        assert!(matches!(admitted.into_current(&adm, &r(&cap2)), Err(Rejection::BasisChanged { .. })));
        assert_eq!(adm.ask(&r(&cap2)).unwrap().answer(), &Answer::Given(false), "the lower cap it now reads refuses the same reservation");
        // another payer's cap cannot admit this payer's reservation
        let theirs = setter.record(&Payer { id: "w2".into() }, Answer::Given(1_000_000)).unwrap();
        assert!(QuestionId::from_question(&r(&theirs)).is_err(), "was served as current: a reservation admitted under someone else's cap");

        let rate_other = rk.record(&RateKey { provider: "p".into(), model: "other".into() }, Answer::Given(Rate { microcents_per_mtok_in: 1, microcents_per_mtok_out: 1 })).unwrap();
        assert!(QuestionId::from_question(&c(&rate_other)).is_err(), "Charge.rate: the rate of another model");

        // calibration and config-as-attestor
        assert_ne!(calibrator("2026-09-20").id(), calibrator("2026-10-01").id());
        assert_ne!(file_state("fetch-policy", "ttl=1d"), file_state("fetch-policy", "ttl=2d"));
    }
}

// =======================================================================================
// dev
// =======================================================================================
mod dev {
    use super::*;

    // The prompt a grader was shown; the provider-call question of `ai_client` is answered as text, this one as a grade.
    #[derive(Question)]
    #[question(kind = "dev.grade-prompt.v1", output = Grade)]
    pub(crate) struct GradePrompt(pub(crate) String);

    // cassettes: recorded replies of a STOCHASTIC attestor, keyed by a sequence index. Each reply is an answer by
    // the attestor named in its fingerprint, about (that attestor, the question hash, the nth call): the index is part of
    // the question, because two asks of a draw-machine are two different draws.
    #[derive(Question)]
    #[question(kind = "dev.cassette-call.v1", output = String)]
    pub(crate) struct CassetteCall {
        pub(crate) attestor: String,
        pub(crate) question: Hash,
        pub(crate) seq: u64,
    }
    pub(crate) fn tape(tape_rev: &str) -> Told<CassetteCall, String> {
        must(Attestor::service(CRATE, "cassette-tape", tape_rev))
    }

    // gold labels: a person's answers. grader validation: a code answer "this grader agrees with gold at this
    // rate". A grade rests on that validation, and `Pass` is a gate over both: an AI-judged row whose grader has not
    // matched gold can never be Pass, because the pass answer reads a validation that says NotMatched. The agreement
    // rate is read from outside, at the gold version it was measured against, so it travels with that version.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct Matched(pub(crate) bool);
    #[derive(Question, Clone)]
    #[question(kind = "dev.grader-check.v1", output = Matched)]
    pub(crate) struct GraderCheck {
        pub(crate) grader: String,
        #[question(state)]
        pub(crate) agreement_permille: Versioned<u64>,
    }
    pub(crate) fn grader_check(grader: &str, gold_rev: &str, agreement_permille: u64) -> GraderCheck {
        GraderCheck { grader: grader.into(), agreement_permille: Versioned::new("gold", gold_rev, agreement_permille).unwrap() }
    }
    pub(crate) fn grader_vs_gold() -> Func<GraderCheck, Matched> {
        must(Function::new(CRATE, "grader-vs-gold", "1", |c| Answer::Given(Matched(*c.agreement_permille.value() >= 900))))
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) enum Grade {
        Pass,
        Fail,
        Unvalidated,
    }
    pub(crate) fn grader_model(model: &str) -> Told<GradePrompt, Grade> {
        must(Attestor::model(CRATE, ModelConfig { name: "grader", model, prompt: "grade", schema: "{}", prompt_digest: "d", parameters: T0 }))
    }
    #[derive(Question)]
    #[question(kind = "dev.grade-gate.v1", output = Grade)]
    pub(crate) struct Gate {
        pub(crate) output: Hash,
        // [named] both answers were held with nothing saying what they were about
        pub(crate) prompt: GradePrompt,
        #[question(upstream, about = self.prompt)]
        pub(crate) grade: Attestation<GradePrompt, Grade>,
        pub(crate) grader: String,
        #[question(upstream, about = GraderCheck::named(self.grader.clone()))]
        pub(crate) validation: Attestation<GraderCheck, Matched>,
    }
    pub(crate) fn pass_gate() -> Func<Gate, Grade> {
        must(Function::new(CRATE, "pass-gate", "1", |g| {
            Answer::Given(match (g.validation.given(), g.grade.given()) {
                (Some(Matched(true)), Some(Grade::Pass)) => Grade::Pass,
                (Some(Matched(true)), Some(_)) => Grade::Fail,
                _ => Grade::Unvalidated,
            })
        }))
    }
    // baseline.json, timing.json, BUGS.md, planted.json: measurements and records OF the system. Out.

    pub(crate) fn demo() {
        let t = tape("tape-7");
        let call = CassetteCall { attestor: "at1.model:x".into(), question: hash("i"), seq: 0 };
        let again = CassetteCall { seq: 1, ..CassetteCall { attestor: "at1.model:x".into(), question: hash("i"), seq: 0 } };
        let a = t.record(&call, Answer::Given("one".into())).unwrap();
        let b = t.record(&again, Answer::Given("two".into())).unwrap();
        assert_ne!(a.question(), b.question());

        let g = grader_vs_gold();
        let bad = g.ask(&grader_check("g", "gold-1", 500)).unwrap();
        let grade = grader_model("grader-2026-06").record(&GradePrompt("o".into()), Answer::Given(Grade::Pass)).unwrap();
        let gate = pass_gate();
        let q = |v: &Attestation<GraderCheck, Matched>| Gate {
            output: hash("o"),
            prompt: GradePrompt("o".into()),
            grade: grade.clone(),
            grader: "g".into(),
            validation: v.clone(),
        };
        assert_eq!(gate.ask(&q(&bad)).unwrap().answer(), &Answer::Given(Grade::Unvalidated));
        let good = g.ask(&grader_check("g", "gold-1", 950)).unwrap();
        let passed = gate.ask(&q(&good)).unwrap();
        assert_eq!(passed.answer(), &Answer::Given(Grade::Pass));
        // new gold labels: the validation is re-derived, and so is the pass
        assert!(matches!(store(&good).into_current(&g, &grader_check("g", "gold-2", 950)), Err(Rejection::BasisChanged { .. })));
        assert!(matches!(store(&passed).into_current(&gate, &q(&bad)), Err(Rejection::BasisChanged { .. })), "a pass cannot outlive the validation it rested on");
        let other_grade = grader_model("grader-2026-06").record(&GradePrompt("something else".into()), Answer::Given(Grade::Pass)).unwrap();
        assert!(QuestionId::from_question(&Gate { output: hash("o"), prompt: GradePrompt("o".into()), grade: other_grade, grader: "g".into(), validation: good.clone() }).is_err(), "Gate.grade");
        // a validation of another grader cannot stand in for this one's
        let other_grader = g.ask(&grader_check("h", "gold-1", 999)).unwrap();
        assert!(QuestionId::from_question(&q(&other_grader)).is_err(), "was served as current: a pass resting on a different grader's validation");
    }
}

// =======================================================================================
// topics (app) and writer (app)
// =======================================================================================
mod topics {
    use super::*;

    // The plan has only table names here, so this is built from the corpus contract's seams.
    // sameness: a pair judgement; an unordered pair; it rests on the resolution answers that made each side a topic.
    #[derive(Question, Clone)]
    #[question(kind = "topics.pair.v1", output = bool)]
    pub(crate) struct TopicPair {
        pub(crate) pair: BTreeSet<String>,
        // [evidence] the resolutions that made each side a topic: a bag, so the mentions are named in the question
        pub(crate) mentions: Vec<corpus::Mention>,
        #[question(upstream, about = self.mentions.clone())]
        pub(crate) evidence: Vec<corpus::Resolver>,
    }
    pub(crate) type PairVerdict = Attestation<TopicPair, bool>;
    pub(crate) fn judge_pair(prompt: &'static str) -> Told<TopicPair, bool> {
        must(Attestor::model(CRATE, ModelConfig { name: "topic-sameness", model: "identity-judge-2026-06", prompt, schema: r#"{"same":"bool"}"#, prompt_digest: "d", parameters: T0 }))
    }
    // relation is DIRECTIONAL (two fields in order, not a set): parent-of is not child-of.
    #[derive(Question)]
    #[question(kind = "topics.directed.v1", output = String)]
    pub(crate) struct Directed {
        pub(crate) from: String,
        pub(crate) to: String,
    }
    pub(crate) fn relation(prompt: &'static str) -> Told<Directed, String> {
        must(Attestor::model(CRATE, ModelConfig { name: "topic-relation", model: "identity-judge-2026-06", prompt, schema: r#"{"relation":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }
    // kind_evidence: kind is EVIDENCE about a topic, an answer like any other, never a gate.
    #[derive(Question)]
    #[question(kind = "topics.of-topic.v1", output = String)]
    pub(crate) struct OfTopic(pub(crate) String);
    pub(crate) fn kind_evidence(prompt: &'static str) -> Told<OfTopic, String> {
        must(Attestor::model(CRATE, ModelConfig { name: "topic-kind", model: "identity-judge-2026-06", prompt, schema: r#"{"kind":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }
    // place_ref: rests on the places lookup answer it was resolved through.
    #[derive(Question)]
    #[question(kind = "topics.place-of.v1", output = String)]
    pub(crate) struct PlaceOf {
        pub(crate) topic: String,
        // [named] the place the topic was resolved through
        pub(crate) looked_up: places::Ask,
        #[question(upstream, about = self.looked_up)]
        pub(crate) lookup: places::Lookup,
    }
    pub(crate) fn place_ref() -> Func<PlaceOf, String> {
        must(Function::new(CRATE, "place-ref", "1", |p| Answer::Given(p.topic.clone())))
    }

    // HOW CORPUS FOLLOWS A MERGE (the plan says nothing): a resolution `Is(topic)` read through the merges that
    // currently apply to that topic. The canonical topic is a Function of (topic, merge table); it rests on the
    // merge answers that justified the table AND carries the table it read with the table's version, so a new merge
    // (or a withdrawn one) makes the stored canonical BasisChanged, and corpus's own `Is(topic)` row is never
    // rewritten: it keeps naming the topic it resolved to, and the reader asks `canonical`.
    #[derive(Question)]
    #[question(kind = "topics.followed.v1", output = String)]
    pub(crate) struct Followed {
        pub(crate) topic: String,
        // [evidence] the merges that currently apply: a bag, so the pairs judged are named in the question
        pub(crate) merged_pairs: Vec<TopicPair>,
        #[question(upstream, about = self.merged_pairs.clone())]
        pub(crate) merges: Vec<PairVerdict>,
        #[question(state)]
        pub(crate) merge_table: Versioned<Option<String>>,
    }
    pub(crate) fn followed(topic: &str, merged_pairs: Vec<TopicPair>, merges: Vec<PairVerdict>, table_rev: &str, merged_into: Option<&str>) -> Followed {
        Followed { topic: topic.into(), merged_pairs, merges, merge_table: Versioned::new("merge-table", table_rev, merged_into.map(String::from)).unwrap() }
    }
    pub(crate) fn canonical() -> Func<Followed, String> {
        must(Function::new(CRATE, "canonical-topic", "1", |f| Answer::Given(f.merge_table.value().clone().unwrap_or_else(|| f.topic.clone()))))
    }

    pub(crate) fn demo() {
        let j = judge_pair("Same topic?");
        let pair = |a: &str, b: &str| TopicPair { pair: BTreeSet::from([a.into(), b.into()]), mentions: vec![], evidence: vec![] };
        let said = j.record(&pair("t1", "t2"), Answer::Given(true)).unwrap();
        assert!(store(&said).into_current(&j, &pair("t2", "t1")).is_ok());
        let _ = (relation("r"), kind_evidence("k"), place_ref());
        let r = relation("r").record(&Directed { from: "a".into(), to: "b".into() }, Answer::Given("part-of".into())).unwrap();
        assert!(matches!(store(&r).into_current(&relation("r"), &Directed { from: "b".into(), to: "a".into() }), Err(Rejection::DifferentQuestion(_))));

        let m1 = corpus::Mention { spelled: "t1".into(), context: hash("c"), topics: Versioned::new("topics", "t1", ()).unwrap(), gazetteer: Versioned::new("gazetteer", "g1", ()).unwrap() };
        assert!(QuestionId::from_question(&TopicPair { pair: BTreeSet::from(["t1".into(), "t2".into()]), mentions: vec![m1], evidence: vec![] }).is_err(), "TopicPair.evidence: a mention named and no resolution held");
        let ask_a = places::ask("a", None, None, "v1");
        let lookup_b = places::geocoder("v6").record(&places::ask("b", None, None, "v1"), Answer::Given(places::LookupAnswer { hits: vec![] })).unwrap();
        assert!(QuestionId::from_question(&PlaceOf { topic: "t".into(), looked_up: ask_a, lookup: lookup_b }).is_err(), "PlaceOf.lookup: the lookup of another place");
        assert!(QuestionId::from_question(&followed("t2", vec![pair("t1", "t2")], vec![], "m0", None)).is_err(), "Followed.merges: a merge named and no verdict held");

        let c = canonical();
        let before = store(&c.ask(&followed("t2", vec![], vec![], "m0", None)).unwrap());
        assert_eq!(before.unverified(), &Answer::Given("t2".to_string()));
        // [evidence] the merge is named in the question now, so a new merge is another question, not a changed basis
        assert!(matches!(before.clone().into_current(&c, &followed("t2", vec![pair("t1", "t2")], vec![said.clone()], "m1", Some("t1"))), Err(Rejection::DifferentQuestion(_))));
        // the merge table moving under the same merges is still a changed basis
        assert!(matches!(before.into_current(&c, &followed("t2", vec![], vec![], "m1", Some("t1"))), Err(Rejection::BasisChanged { .. })));
    }
}

mod writer {
    use super::*;

    // written_cache: the model and prompt are the attestor; time is an explicit part of the QUESTION (present_as_of),
    // so it is never a staleness rule. A different "now" is a different question, not an old answer.
    #[derive(Question)]
    #[question(kind = "writer.writing.v1", output = String)]
    pub(crate) struct Writing {
        pub(crate) material_hash: Hash,
        pub(crate) window: (i64, i64),
        pub(crate) present_as_of: i64,
    }
    pub(crate) fn writer(prompt: &'static str) -> Told<Writing, String> {
        must(Attestor::model(CRATE, ModelConfig { name: "writer", model: "writer-model-2026-06", prompt, schema: r#"{"article":"..."}"#, prompt_digest: "d", parameters: T0 }))
    }

    pub(crate) fn demo() {
        let w1 = writer("Write.");
        let w2 = writer("Write better.");
        let q = |now| Writing { material_hash: hash("m"), window: (0, 10), present_as_of: now };
        let a = store(&w1.record(&q(100), Answer::Given("article".into())).unwrap());
        assert!(a.clone().into_current(&w1, &q(100)).is_ok());
        assert!(matches!(a.clone().into_current(&w1, &q(101)), Err(Rejection::DifferentQuestion(_))), "a new 'now' is a new question");
        assert!(matches!(a.into_current(&w2, &q(100)), Err(Rejection::AttestorChanged(_))));
    }
}

// =======================================================================================
// cross-cutting findings
// =======================================================================================
mod staleness {
    use super::*;

    // Finding 5: "ONE declared staleness rule per kind: DeciderBump | UpstreamBump | Ttl | OperatorRevive | Never".
    // Four are already crate outcomes; Ttl is a column; Never is a Function with a version nobody bumps, written on purpose.
    // "Waiting for a person" is not an answer: the code that goes to ask returns its own error, and nothing is recorded.
    struct Waiting;
    #[derive(Question)]
    #[question(kind = "staleness.check-text.v1", output = bool)]
    struct CheckText(String);
    // A question names its answer type, so each way the demo below answers one text is a question of its own.
    #[derive(Question)]
    #[question(kind = "staleness.draw-text.v1", output = String)]
    struct DrawText(String);
    #[derive(Question)]
    #[question(kind = "staleness.grandfathered-text.v1", output = ())]
    struct GrandfatheredText(String);
    // The judge of a withdrawal: the same fields as `Withdraw`, answered yes or no.
    #[derive(Question)]
    #[question(kind = "staleness.withdraw-verdict.v1", output = bool)]
    struct WithdrawVerdict<Q: Question, A> {
        of_input: QuestionId,
        of_attestor: AttestorId,
        of_answer: AnswerDigest,
        #[question(upstream, about = self.of_input)]
        target: Attestation<Q, A>,
    }
    impl<Q: Question, A: Clone> WithdrawVerdict<Q, A> {
        fn of(target: &Attestation<Q, A>) -> Self {
            WithdrawVerdict { of_input: *target.question(), of_attestor: *target.attestor(), of_answer: *target.answer_digest(), target: target.clone() }
        }
    }
    fn waiting_for_a_person(who: &Told<CheckText, bool>, q: &CheckText) -> Result<Result<Attestation<CheckText, bool>, RecordFailed>, Waiting> {
        let reply: Option<bool> = None;
        let said = reply.ok_or(Waiting)?;
        Ok(who.record(q, Answer::Given(said)))
    }

    pub(crate) fn demo() {
        // AttestorBump -> Rejection::AttestorChanged (shown in every section)
        // UpstreamBump -> Rejection::BasisChanged (every section)
        // Ttl -> Row.until (shapes, config)
        // OperatorRevive -> a fault register that the basis rests on (ai_client), or a Withdraw by a person (shapes, corpus)
        // Never:
        let forever = must(Function::new(CRATE, "grandfathered", "forever", |_: &GrandfatheredText| refused("identity only")));
        let ident = serde_json::to_value(forever.identity()).unwrap();
        assert_eq!((ident["name"].as_str(), ident["version"].as_str()), (Some("grandfathered"), Some("forever")));

        // Finding 9: a stochastic attestor is a draw. Same attestor, same question, two answers: both are real
        // attestations, they compare unequal, and which one to keep is the caller's rule (first wins, here).
        let m: Told<DrawText, String> = must(Attestor::model(CRATE, ModelConfig { name: "draw", model: "m-2026", prompt: "p", schema: "{}", prompt_digest: "d", parameters: T0 }));
        let q = DrawText("q".into());
        let first = m.record(&q, Answer::Given("a".into())).unwrap();
        let second = m.record(&q, Answer::Given("b".into())).unwrap();
        assert_eq!((first.question(), first.attestor()), (second.question(), second.attestor()));
        assert_ne!(first.answer(), second.answer());
        // a withdrawal of `first` is not a withdrawal of `second`: the answer is part of the withdrawal's question,
        // so the two are two rows and neither overwrites the other, and the first does not answer for the second.
        let person = || must(Attestor::<Withdraw<DrawText, String>, Withdrawn>::human(CRATE, "person", "g"));
        let w = person().record(&Withdraw::of(&first), Answer::Given(Withdrawn { because: "x".into() })).unwrap();
        let w2 = person().record(&Withdraw::of(&second), Answer::Given(Withdrawn { because: "y".into() })).unwrap();
        assert_ne!(row_key(&person(), &Withdraw::of(&first)), row_key(&person(), &Withdraw::of(&second)), "two withdrawals, two rows");
        assert!(matches!(store(&w).into_current(&person(), &Withdraw::of(&second)), Err(Rejection::DifferentQuestion(_))));
        assert!(store(&w2).into_current(&person(), &Withdraw::of(&second)).is_ok());
        // anything that rests on `first` does not follow `second` silently either
        let judge = must(Attestor::<WithdrawVerdict<DrawText, String>, bool>::service(CRATE, "judge-withdrawal", "1"));
        let about_first = judge.record(&WithdrawVerdict::of(&first), Answer::Given(true)).unwrap();
        let mut about_second = WithdrawVerdict::of(&second);
        about_second.of_answer = *first.answer_digest(); // same question as `first`'s, but resting on `second`
        assert!(matches!(store(&about_first).into_current(&judge, &about_second), Err(Rejection::BasisChanged { .. })));

        // "waiting for a person" or "provider down" is not an answer, so nothing is stored (and the library has no error for it: the call is the caller's)
        let asker = must(Attestor::<CheckText, bool>::human(CRATE, "person:asker", "g1"));
        assert!(waiting_for_a_person(&asker, &CheckText("q".into())).is_err());
    }
}

/// Records the sort listed that are not decisions, and so are not in the crate. Each reason is the sort's own
/// category. The point of the list is that none of them is hiding an answer that should have been a row above.
const BELONGS_TO_THE_USER: &[(&str, &str)] = &[
    ("archive.attempt (all outcomes), blob, intent; web closed-wall memory", "SEEN / WORK: what the web showed or what our fetch did"),
    ("web paid search listing (query, door, ranked hits)", "SEEN gap: a seen-store is missing; not a decision"),
    ("corpus.response edge (stated_by Metadata)", "SEEN: the platform stated it"),
    ("corpus.mention_candidate", "derived beside its question (an index of Ambiguous)"),
    ("jobs.job, run, schedule", "WORK / ASKED / standing intent"),
    ("budget.payer_day, allowance, meter, reservation (open + settled), grant, lookup_charge", "DID / counters / entitlement ledger"),
    ("provider place", "owned by the Places crate: the shared geocoding provider records a place the first time it is resolved; Attest does not use or write this table"),
    ("search.search, seed, area_shown, round, lead, pass*, not_arrived, look, unjudged, kept_from, filing_event", "ASKED / SHOWN / OBSERVED / WORK"),
    ("folders.scope, root, unfiled, event", "ASKED / derived union-find / WORK / audit log"),
    ("acquisition.list, source, standing_change, follow, visit, item", "ASKED / audit / WORK / SEEN"),
    ("identity.* (account, session, key, invite, factor, policy, challenge, request_log)", "ENTITY and credentials"),
    ("app.edition JSON, saved expression / watch spec + seen-set, workspace_payer", "SHOWN / ASKED / config row"),
    ("ai-client journal rows, requeue/fix state", "DID / WORK"),
    ("shapes.head, learn_log, applied_day", "derived pointer / WORK / telemetry"),
    ("dev baseline.json, timing.json, BUGS.md, planted.json", "measurements OF the system"),
    ("extraction (old) pack/pass_receipt/..., researcher (old) research.*", "superseded designs; the patterns worth keeping (reply text in the answer, superseded_by = Withdraw, laws_version = state) are covered above"),
];

fn main() {
    corpus::demo();
    places::demo();
    shapes::demo();
    search::demo();
    folders::demo();
    acquisition::demo();
    ai_client::demo();
    config::demo();
    dev::demo();
    topics::demo();
    writer::demo();
    staleness::demo();
    println!("ok: {} records left out as not decisions", BELONGS_TO_THE_USER.len());
}
