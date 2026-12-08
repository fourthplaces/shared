# attest

Record answers together with who gave them and what they were made on top of, and know
when they have gone stale. No I/O, no async, no runtime, no storage: you bring the database.

**A stored answer is current when it is an answer this attestor could give today, to today's
question, resting on today's basis.** Nothing smarter: no clock, no judgement of whether a
difference would have mattered.

- **Question id** (`QuestionId`): one canonical identity per question.
- **Attestor id** (`AttestorId`): a hash of everything that could change who answers (model +
  prompt + schema + settings, or function + version, or API + version, or person +
  guidelines), plus the crate that wrote it. It prints as `at1:` and 64 lowercase hex digits, a form that
  is frozen, and it can be read (`Display`, `Serialize`) but never made from text.
- **Answer**: `Given(value)` or `Declined { detail }`. Never a default. Its digest
  (`an1:..`) is computed over a canonical encoding, so it is the same in every process.
- **Basis**: the other answers this one was made on top of, and the outside state it read.
  An upstream answer is remembered by *what it said* and *which role said it*, not by which
  version of that role: a new version that says the same thing changes nothing below it. (A
  refusal is remembered by its words as well: see "Early cutoff".)
- **Currency**: an answer read back from storage is a `Stored`, which cannot be used until
  `into_current` checks it against today's attestor, the actual question, and what it rests
  on. A rejection says why.
- **No forgery**: an `Attestation` can only come out of `Function::ask` (a function the
  library runs), `Attestor::record` (an answer you obtained elsewhere, for a model, a person or
  a service), or out of that check. Not from a struct literal, not from deserializing, not from
  a string.
- **Nothing left out**: a question is written with a derive, so a field of it must be
  accounted for. A function is a plain function pointer, so it cannot capture a setting (it can
  still read a `static`, the clock or a const generic, which nothing here sees: see "A function").
  A model is spelled out field by field.
- **What the function reads is what the id hashed**: a set is a `BTreeSet`, a map a `BTreeMap`,
  a set of answers an `AnswerSet`. Each is already in order and without repeats when the
  question is built, so one id is one value, never "the same set as `[b, a, a]`" handed over as
  `[b, a, a]`.
- **Nothing unstorable**: an answer is read back through JSON when it is asked or recorded, and
  refused then if it does not come back as the same value (a NaN float, `Some(None)`, a map JSON
  cannot write, an untagged enum, most `HashSet`s). `-0.0` through a database that prints it `0.0`
  and an integer whose Rust width changed read back the same. A stored answer is checked against
  the digest written beside it, so an edited row is refused at read, loudly.

## Reading the types

`Q` is the question's type and `A` the answer's. A question names its answer type
(`#[question(kind = "..", output = AnswerType)]`, `Q::Output`), and every attestor is built for
exactly that type: `Attestor<Q, A>` needs `Q: Question<Output = A>`, so one question is never answered
as `Cents` by one attestor and as `Dollars` by another in one build. Two types make attestations.
`Function<Q, A>` is code the library runs (`ask`); `Attestor<Q, A>` is everything else (`record`): a
model, a person, a vendor. Each has only the method that is true of it, so a model cannot be asked and
a function cannot be handed an answer. Both deref to a `Reader<Q, A>`, which can check rows and
nothing else.

`CrateName` is the *compiled crate* name of the code the constructor is written in (`crate_name!()` reads it from
`module_path!()`), as rustc spells it: not the Cargo package name, so a package `ai-client` is `ai_client`, and an
example or a binary is its target's name. A one-crate app has one crate name. A binary and a library that are two
crates speak as two crate names, so the same logical attestor written in both is two roles.

## Start with a model (an answer obtained elsewhere)

The library does no I/O and has no async, so a model client you have to `.await` cannot be
called from inside it. You call it, then record what it said under the model's identity.
Whoever holds a `&Attestor<_, _>` can say anything in its name, so keep it private to
the code that really called the model, and give checking code a `Reader`.

```rust
use attest::{crate_name, Answer, Attestor, Question, ModelConfig};
use std::collections::BTreeSet;

#[derive(Question)]
#[question(kind = "example.ticket.v1", output = String)]
struct Ticket {
    text: String,
    tags: BTreeSet<String>, // a set: order and repeats of tags do not matter
}

const PROMPT: &str = "Classify the ticket."; // send this very const, and hash this very const
let triage: Attestor<Ticket, String> = Attestor::model(crate_name!(), ModelConfig {
    name: "triage",
    model: "some-model-2025-06-01",
    prompt: PROMPT,
    schema: r#"{"enum":["urgent","routine"]}"#,
    prompt_digest: "3f9a0c", // your prompt type's own digest of what it sent; required, so it cannot be forgotten
    parameters: &[("temperature", "0")],
})?;

let ticket = Ticket { text: "server is on fire".into(), tags: ["ops".to_string()].into() };
// ... your own `client.complete(PROMPT, ..).await` happens here, then:
let attestation = triage.record(&ticket, Answer::Given("urgent".to_string()))?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`crate_name!()` is the name of the crate it is written in, as rustc spells it (a package `ai-client` is `ai_client`;
an example or a binary is its target's name), taken from `module_path!()`, so no environment variable is read. Write it once,
`const CRATE: CrateName = crate_name!();`, and pass it to every constructor. A kit crate that several
other crates share should take a `CrateName` parameter instead, or every one of them speaks as the
kit. Renaming the crate gives every attestor it owns a new id, and every stored row is then not
current; pick the name once.

**Names.** An attestor's `name`, a person's `labeller`, a `version`, a `Versioned` state's name and version,
a model setting's key, and a question's `kind` are identifiers, and each is checked once, when it is built,
with the Unicode standard's own rules (`unicode-security` for UTS #39, `unicode-normalization` for NFC; this
crate keeps no table of its own): it is in NFC, every character is one an identifier may hold (letters,
digits, `. _ - :`; no zero-width or bidirectional control, no space, no symbol such as `+` or `/`), and it is
in one script. So `"triage "`, `"tri\u{200b}age"` (a zero-width space), `"cafe\u{301}"` (the decomposed
spelling), and a Latin word with a Cyrillic "a" in it are each refused, with the reason, instead of being a
second name that prints as the first. A kind is also lowercase. The model identifier is the one string that
is not ours: each piece between `/` is checked the same way, and the slash is the provider's.

The fields of `ModelConfig`, each one part of who answers:

- `name`: what this model is *for* (`"triage"`). It is the model's **role**. An answer that rests
  on this model's answer remembers the role, not the prompt or the model, so a new prompt that
  says the same words changes nothing below it. Two models with two purposes get two names; one
  name is one role.
- `model`: the string the owner chooses to put in the id for "which model". It is hashed, so changing it changes the attestor's id and
  every row stored under the old one goes not-current. Two honest uses: the provider's exact, dated identifier (a new release then re-asks),
  or a fixed label of the owner's own (`"learn-layout-models"`) when the owner must not re-ask whenever the vendor's routing changes; every
  caller written so far passes a label, and keeps the model that really answered in its own row. This crate cannot tell which one it was given.
- `prompt` and `schema`: `'static`, so a `const` or an `include_str!`. A prompt built per question
  (`format!`) does not compile: it would be one attestor, and one registry row, per question. What
  varies goes in the question.
- `prompt_digest`: the digest of the prompt as its owner computes it (the one that leaves the model out). **Required**: a
  model attestor without one does not compile. It is hashed like any other part, and a store that records which prompt an
  answer came from reads it back with `identity().prompt_digest()`. A `parameters` entry named `prompt_digest` is refused.
- `parameters`: every other knob that changes the output. A setting with no value is refused (to say
  "not set", leave it out); the value is otherwise exactly what you wrote.

A model with no prompt (an embedding model) is a `service` (the vendor's API at one version); a
model with no schema writes what it is asked for, `schema: "text"`. Neither field is allowed to be
empty, because an empty one is almost always one somebody forgot.

What to put in `parameters`: every knob that can change the output, including the ones that are
not the model's (a timeout and a retry count change what you get back; so does the version of
the code that renders the question into the message and the code that parses the reply).
Write `model` once, here (a dated snapshot, or a fixed label of your own: see `model` above); keep the served-by model and any system
fingerprint in your own column. To disown a batch of bad answers, bump a `parameters` entry
(`("epoch", "2")`); never delete rows. `parameters` and everything else in an identity is written to
your registry row (`identity()` serializes), so a secret (an API key) never goes in it.

## A function (the library runs it)

A function is a function pointer, so a closure that captures nothing. That is the point: it
cannot be handed a setting, a client or a counter that the identity would not know about.
Whatever it reads is in the question; if it reads a table, hold the table as a `Versioned` value
in the question. The `name` is `'static` (written in the code, never built per question); the
`version` is data you bump when the behaviour changes: a counter, a date, or the hash of the file
the function is written from. A function pointer can still *reach* a `static`, the clock, the
environment, a file, and a const generic (`price::<0>` and `price::<500>` are two plain function
pointers with one id): nothing here can see any of those. The version is your promise that the
code is pure, and a setting belongs in the question, never in a const generic.

```rust
use attest::{crate_name, Answer, Function, Question, QuestionId, Rejection, Stored};

#[derive(Question)]
#[question(kind = "example.sentence.v1", output = u64)]
struct Sentence(String);

let words = Function::new(crate_name!(), "word-count", "1", |s: &Sentence| {
    match s.0.split_whitespace().count() {
        0 => Answer::Declined { detail: "no words".into() },
        n => Answer::Given(n as u64),
    }
})?;

// Ask, store (any serde format that has field names), read back.
let question = Sentence("the quick brown fox".into());
let attestation = words.ask(&question)?;
let row_json = serde_json::to_string(&attestation)?; // your value; your key: see "Storing rows"

let stored: Stored<u64> = serde_json::from_str(&row_json)?;
let current = match stored.into_current(&words, &question) {
    Ok(still_good) => still_good,
    Err(why) => {
        println!("re-asking: {why}");
        words.ask(&question)? // never reached here
    }
};
assert_eq!(current.given(), Some(&4));

// The code changed and you bumped the version: the old row is not current any more.
let v2 = Function::new(crate_name!(), "word-count", "2", |s: &Sentence| {
    Answer::Given(s.0.split_whitespace().count() as u64)
})?;
let stored: Stored<u64> = serde_json::from_str(&row_json)?;
match stored.into_current(&v2, &question) {
    Err(Rejection::AttestorChanged(old)) => {
        // old.unverified() is still readable (to show while refreshing).
        assert_ne!(old.attestor(), v2.id());
    }
    _ => unreachable!(),
}
# assert_eq!(QuestionId::from_question(&question)?.to_string(), attestation.question().to_string());
# Ok::<(), Box<dyn std::error::Error>>(())
```

A model cannot be asked and a function cannot be handed an answer; each is a compile error (the
stock "no method named `ask`" or "no method named `record`"; the type is what tells you which kind
of attestor you hold). A person and a vendor's API are built like the model, with `Attestor::human`
and `Attestor::service`, and take `record`. The library never runs a model, a service or a person:
you call them, then `record`.

## When an answer rests on something

A question is what is asked. What an answer was *made on top of* is a separate thing: other
answers, and outside state at a version (a table's revision, a rules file's hash, a day). Mark
the field. A field that holds another answer (an `Attestation`) or a `Versioned` and is
not marked does not compile: the error names the two marks. An upstream field also says what its
answer must be about (below). A stored answer is current only while
its question, its attestor **and** what it rests on are all unchanged; if only the last moved, you
get `Rejection::BasisChanged`, which is neither "wrong lookup" nor "new attestor", and which
carries what moved.

```rust
use attest::{crate_name, Answer, Attestation, Attestor, Question, QuestionId, Rejection, Stored, Versioned};

#[derive(Question)]
#[question(kind = "example.document.v1", output = String)]
struct Document(String);

// A proofread of a translation. The translation is part of what the proofread is made on top of.
// The document is part of the question; the style guide is outside state at a version, and the
// state holds the guide itself, so editing its text without moving the label is still noticed.
const STYLE_GUIDE: &str = "Prefer short sentences.";
#[derive(Question)]
#[question(kind = "example.proofread.v1", output = bool)]
struct Proofread {
    document: Document,
    // What the answer held here must be about, written once, from the question's own fields. A translation
    // of another document cannot be held: the question then has no id, so it is not asked and not looked up.
    #[question(upstream, about = self.document)]
    translation: Attestation<Document, String>,
    #[question(state)]
    style_guide: Versioned<&'static str>,
}

let translate: Attestor<Document, String> = Attestor::service(crate_name!(), "translate", "1")?;
let proofreader: Attestor<Proofread, bool> = Attestor::service(crate_name!(), "proofread", "1")?;
let doc = || Document("...".into());

let t1 = translate.record(&doc(), Answer::Given("une phrase".to_string()))?;
let proofread = |t: &Attestation<Document, String>| -> Result<Proofread, Box<dyn std::error::Error>> {
    Ok(Proofread { document: doc(), translation: t.clone(), style_guide: Versioned::new("style-guide", "2026-10", STYLE_GUIDE)? })
};
let approved = proofreader.record(&proofread(&t1)?, Answer::Given(true))?;

// A translation of some other document is not this document's, and says so before anything is paid for.
let other = translate.record(&Document("something else".into()), Answer::Given("autre chose".to_string()))?;
assert!(QuestionId::from_question(&proofread(&other)?).is_err());

// The document is translated again with a different result (same document, same translator).
let t2 = translate.record(&doc(), Answer::Given("une autre phrase".to_string()))?;
let stored: Stored<bool> = serde_json::from_str(&serde_json::to_string(&approved)?)?;
let why = stored.into_current(&proofreader, &proofread(&t2)?).unwrap_err();
assert!(matches!(why, Rejection::BasisChanged { .. }));
println!("{why}"); // names the answer that moved: what it rested on, and what it rests on now

// The guide's text is edited and nobody moves the label: the value is compared too.
let stored: Stored<bool> = serde_json::from_str(&serde_json::to_string(&approved)?)?;
let edited = Proofread { style_guide: Versioned::new("style-guide", "2026-10", "Prefer long sentences.")?, ..proofread(&t1)? };
assert!(matches!(stored.into_current(&proofreader, &edited), Err(Rejection::BasisChanged { .. })));
# Ok::<(), Box<dyn std::error::Error>>(())
```

Each thing an answer rests on is filed under the field that held it. So two fields of one type
that trade their answers (`before` and `after`, `left` and `right`), a `Vec` of upstream answers
in another order or with a repeat, and an `Option` that moves from one slot to the other are each
a changed basis and `BasisChanged`, with the rejection naming the fields; the question's id does
not move, because the id does not move when the world does. Where which-is-which really does not
matter (a pair of documents compared, in either order; the votes of a panel), hold an
`AnswerSet<Attestation<Q, A>>`: it is built from any answers, already in order and without repeats, and
files them all under one name. Your function iterates the set, so what it reads is what the basis
records. (A `Vec` is the ordered form: there the order and the repeats are in the basis too.)

A question with a field it rests on must also have a field that is part of it, or every instance
of it would have one id; and that field must tell instances apart (the document's id, not a
constant). Two instances that share an id share one row slot: each overwrites the other's row and
every check of one is `BasisChanged` for the other.

**Early cutoff.** An upstream answer is remembered by the question it was about, the *role*
that gave it (kind, crate and name; a person's labeller) and a digest of what it said. If a
model's prompt is bumped and it says the same words again, nothing below it is stale; if it says
different words, everything that rests on those words is. A different role that says the same
words (a person, say, or another model) is still a different role. Early cutoff holds across a
change of the upstream's *attestor*; it does not hold across a change of the upstream's
*question*: the link names the question, so when the thing being asked is edited (a source file
changes by a comment and the build's output is identical) the dependent is `BasisChanged` all the
same.

An answer rests on the decision, and only the decision. Put into an answer a confidence, the
offsets of a quote, or the model's reasoning, and every new draw of it moves the digest and
re-asks everything below, whatever the decision was. Keep those in your own column and answer
with what a function downstream decides on.

An upstream field holds the `Attestation` itself (or a `&Attestation`, when the question should not own a
copy and no function reads it), so the value a function reads and the value the basis records are the same
value, and a derived field cannot drift from what the answer rests on. Read `given()`, and the `detail` of a
refusal if you must: a link to a refusal remembers its words, so a reworded refusal is a changed basis (a given
answer has no words, so a new version that says the same thing still changes nothing). A function that returns
the upstream's `attestor()` or its `basis()` depends on something the basis does not compare (the version is
deliberately not compared), so do not read those in a function. And an `Attestation` that passed
`into_current` against a reader of a retired constructor is "proven" for that reader, not for
today's. When what you read comes from outside, hold it as a `Versioned<T>`: the value cannot be
reached without its version on the record, and the value itself is compared too, so reusing a
version label for a different value is still a basis change. The converse costs: bumping the
label with identical content is a changed basis, and re-asks everything that rests on it, so bump
it when the content moved. A table is a `BTreeMap`, a list of rules a `BTreeSet` or a `Vec`
(all of them are `Encode`, so they go inside a `Versioned`).

`Versioned<()>` has no value, so the label is the only protection and a hand-typed label that
nobody bumps protects nothing; and a function cannot read what is not there, so a function that
needs the day cannot take it from a `Versioned<()>`. Use `()` only where the label *is* the whole
state and no function reads it; where one does, hold the day as the value
(`Versioned::new("day", today.clone(), today)`). If the value is itself a question that rests on answers,
those travel with it. The name is a `&'static str` (one name per table, written in the code). A
large value costs its size on every `Versioned::new` (a 50,000-row table took 15.8 ms): hold its
32-byte hash instead (`[u8; 32]`, computed once when you load the table), and build the
`Versioned` once per revision and clone it.

`Role` is not `Encode`, so a question cannot name a role in a field. Hold the `Attestation` and nothing
else: the basis carries the role of the answer it rests on.

### What an answer is about

Every upstream field says what its answer is about, with `about = ...`, and it is checked wherever the
question is turned into an id: `QuestionId::from_question` (an `Err`: a question like that has no id, so there is no key to
look a row up by), `ask` and `record` (a `RecordFailed`, before anything is stored), `into_current`
(`DifferentQuestion`). There is no unchecked way to hold an answer, and no check to remember at the call site.
`#[question(upstream)]` alone does not compile.

```rust,ignore
#[question(upstream, about = self.document)]              // the question holds the question the answer is about
#[question(upstream, about = DocId(self.at.doc))]         // or builds it from what it holds: a part of this question
#[question(upstream, about = self.of_input)]              // or a `QuestionId` it carries (a ruling names what it rules on)
#[question(upstream, about = Pick { words: self.words.clone() })] // an `Option` of answers: the same, when there is one
#[question(upstream, about = Rules::named(self.txn.clone()))]     // a question that itself rests on answers: named by its own fields
#[question(upstream, about = self.pages.clone())]         // a `Vec` or an `AnswerSet` of answers: a `Vec` of questions
```

The expression is written once, on the field, and the compiler checks its type against the answer's. It
can build the question from another upstream field too (an override of *this* quote:
`about = Override { of_input: *self.quote.question(), quote: self.quote.clone(), .. }`).

A question that itself rests on answers or on state (`Rules` above) cannot be built without them, and a later
stage rarely holds them. Every question that is not generic has `Question::named(..)`, which takes the fields
that are part of it, in the order they are declared, and nothing it rests on. A wrong argument (two strings
swapped) is a different question than the held answer is about, so it is refused like any other mismatch, never
accepted. Holding the whole question in a plain field also works, but a question held that way brings what it
rests on into this one's basis, so an answer moving upstream of it moves this one too.

If the question's other fields do not say what the answer is about, the question is missing a field, and
the fix is to add it (a spend that holds a cap needs to say whose). That is the check working: the old
shape accepted any answer of the right type, and served the row as current.

What it does not do: where the answers are a bag the caller gathered (the lookups that justified an edge, the
piles that existed), nothing in the question says which ones, so there is nothing to check them against. The
question has to name them (`consulted: Vec<Ask>`), which puts them in the question's id: a lookup more is another
question, no longer the same question with a changed basis.

`attest` does not forbid two answers that rest on each other across rounds (A on B, then B on
A): each round leaves the other not current. To iterate, make a new answer that rests on the
previous one.

## A person

A person *deciding a question* rests on nothing from the model, so re-drawing the model never
erases their work: record it under `Attestor::human`, as its own row beside the model's. A
person *ruling on one specific answer* (an approval, an override) is a question about the thing
ruled on, and it rests on that answer:

```rust
use attest::{crate_name, Answer, AnswerDigest, Attestation, Attestor, Question};

#[derive(Question)]
#[question(kind = "example.item.v1", output = u64)]
struct Item(String);

// "this answer, to this item, is overridden". The digest is in the question so that overriding one
// draw is not overriding another; the upstream is the basis, so the ruling is not current for a
// different answer. The attestor is NOT in the question: a model bump that says the same words
// leaves the ruling current (early cutoff), where an `of_attestor` field would drop the person's row.
#[derive(Question)]
#[question(kind = "example.override.v1", output = String)]
struct Override {
    item: Item,
    of_answer: AnswerDigest,
    #[question(upstream, about = self.item)]
    target: Attestation<Item, u64>,
}

let counter_v1: Attestor<Item, u64> = Attestor::service(crate_name!(), "counter", "1")?;
let counter_v2: Attestor<Item, u64> = Attestor::service(crate_name!(), "counter", "2")?;
let reviewer: Attestor<Override, String> = Attestor::human(crate_name!(), "reviewer:7", "guide-2026-09")?;

let item = || Item("p".into());
let (first, second) = (counter_v1.record(&item(), Answer::Given(1))?, counter_v1.record(&item(), Answer::Given(2))?);
let rule = |t: &Attestation<Item, u64>| Override { item: item(), of_answer: *t.answer_digest(), target: t.clone() };
let r1 = reviewer.record(&rule(&first), Answer::Given("wrong".to_string()))?;
let r2 = reviewer.record(&rule(&second), Answer::Given("wrong".to_string()))?;
assert_ne!(r1.question(), r2.question(), "two rulings are two rows");

// The counter's code is bumped and it says the same thing: the reviewer's ruling is still current.
let again = counter_v2.record(&item(), Answer::Given(1))?;
let stored: attest::Stored<String> = serde_json::from_str(&serde_json::to_string(&r1)?)?;
assert!(stored.into_current(&reviewer, &rule(&again)).is_ok());
# Ok::<(), Box<dyn std::error::Error>>(())
```

Keep `of_attestor: AttestorId` in the question only when a ruling really is about one attestor's
output and must not carry over to another's: a version bump of that attestor then puts the
ruling out of reach, and the person is asked again.

A person's row says a person answered *this* question. When the question is edited it is a new
question with a new id: do not `record` the person's old answer under it to carry it forward (a
stable identity kept in your own column makes that tempting), because the row would then say a
person saw a question nobody showed them. Ask the person again, or keep the old row as the old
question's.

`Attestor::human(crate_name, labeller, guidelines)` asks for guidelines. If the people you have work
to none, pass a constant (`"v1"`) and bump it when the instructions you give them change; the
`labeller` is any stable id for the person (it is called the name in the registry row, under the
key `labeller`).

A person is a different *role* from the model even when they agree, so an answer that rested on
the model's words is re-asked once the person's answer stands in for it, even if the words are the same.

Which answer wins (a person over a model, an override over an answer) is a policy only your
application can state, and **adjudication is itself an answer**: record the choice as a question
that rests on both, never a flag that rewrites the others. Bump a person's `guidelines` only when
old labels would be wrong under the new rules: bumping it makes every label by that labeller not
current and hands control back to the model.

## Answers made of other answers

A cascade (a cheap stage, then a dear one), a vote, a pipeline: write the combination as a
`Function` over a question that rests on the parts' answers. Each part is its own attestor, and
its answer is stored under its own id; the combining function is pure code over what they said.

```rust
use attest::{crate_name, Answer, Attestation, Attestor, Function, Question, Rejection, Stored};

#[derive(Question)]
#[question(kind = "example.q.v1", output = bool)]
struct Q(String);

#[derive(Question)]
#[question(kind = "example.cascade.v1", output = bool)]
struct Cascade {
    q: Q,
    #[question(upstream, about = self.q)]
    cheap: Attestation<Q, bool>,
    #[question(upstream, about = self.q)]
    dear: Option<Attestation<Q, bool>>, // only asked when the cheap stage had no answer
}

// The rule that combines the parts is this function; bump its version when the rule changes.
let decide = Function::new(crate_name!(), "cheap-then-dear", "1", |c: &Cascade| match (c.cheap.given(), c.dear.as_ref().and_then(|d| d.given())) {
    (Some(yes), _) | (None, Some(yes)) => Answer::Given(*yes),
    (None, None) => Answer::Declined { detail: "neither stage answered".into() },
})?;
let cheap = Function::new(crate_name!(), "cheap", "1", |q: &Q| {
    if q.0.is_empty() { Answer::Declined { detail: "nothing to judge".into() } } else { Answer::Given(true) }
})?;
let dear: Attestor<Q, bool> = Attestor::service(crate_name!(), "dear", "1")?;

// An easy question: the cheap stage settles it and the dear stage is never paid for.
let easy = || Q("a".into());
let settled = decide.ask(&Cascade { q: easy(), cheap: cheap.ask(&easy())?, dear: None })?;
assert_eq!(settled.given(), Some(&true));

// A hard one: the cheap stage has nothing to say, so the dear stage is asked, and the answer rests on it.
let hard = || Q(String::new());
let cheap_said = cheap.ask(&hard())?;
let decided = decide.ask(&Cascade { q: hard(), cheap: cheap_said.clone(), dear: Some(dear.record(&hard(), Answer::Given(true))?) })?;

// The dear stage is drawn again and says something else: the combined answer is noticed as stale.
let redraw = dear.record(&hard(), Answer::Given(false))?;
let stored: Stored<bool> = serde_json::from_str(&serde_json::to_string(&decided)?)?;
let now = Cascade { q: hard(), cheap: cheap_said, dear: Some(redraw) };
assert!(matches!(stored.into_current(&decide, &now), Err(Rejection::BasisChanged { .. })));
# Ok::<(), Box<dyn std::error::Error>>(())
```

Why a function and not a bundle of attestor ids: an answer that names its parts in its attestor
id rests on none of their answers (a re-draw of a part is never noticed), and the id moves when
*any* part does, including a part that never ran for this question: a prompt bump of the dear
stage would re-ask every row the cheap stage settled. A function over `Option<Attestation>` has
neither fault: a row that never needed the dear stage never rested on it. A pipeline of code
steps with no answers of their own (a cleaner, a date parser) is one `Function` whose `version`
carries each step's revision (`"clean-4-dates-2"`), or a model whose `parameters` do.

## When the call fails

The model said "no", or the model could not be reached: these are different things, and only the first is an answer.

- The model answered but declined, or answered in the wrong shape: that is an answer on record,
  `Answer::Declined { detail }`. It is stored, current for as long as its attestor and basis are,
  and not paid for twice. There is no category of "why": a caller that must branch on the reason
  writes the reasons as variants of its own answer type (`Given(Triage::NotApplicable)`). Anything inside a
  `Given` is hashed, so keep a model's free-text rationale in your own column; the `detail` of a
  `Declined` is not in the answer's digest (two refusals are one draw), but what rests on a
  refusal rests on its words, so a reworded refusal is a changed basis for it.
- The call itself failed (network, quota, nobody has looked yet): that is your own code's error, and
  the library has no type for it, because the library never runs a call. Return it from your function
  and record nothing: the question stays open. `RecordFailed` is only what `record` and `ask` return
  when the *answer* cannot be recorded (a NaN, a value that does not read back as itself, a question
  that holds an answer about something other than what it says), and then asking again changes
  nothing, so there is nothing to retry:

```rust
use attest::{crate_name, Answer, Attestor, Question};

#[derive(Question)]
#[question(kind = "example.text.v1", output = String)]
struct Text(String);

fn fetch(_: &Text) -> Result<String, std::io::Error> { Ok("une phrase".into()) } // your client

let translator: Attestor<Text, String> = Attestor::service(crate_name!(), "translate", "1")?;
let page = Text("p".into());
let mut tries = 0;
let recorded = loop {
    match fetch(&page) {
        Ok(text) => break translator.record(&page, Answer::Given(text)), // recorded, or refused for good
        Err(_) if tries < 3 => tries += 1, // an outage: the same call can work later
        Err(e) => return Err(e.into()),
    }
};
assert!(recorded.is_ok());
# Ok::<(), Box<dyn std::error::Error>>(())
```

A function that panics panics out of `ask`: the library does not contain it.

## Storing rows

A row is about one question *and* one attestor, so key it by both:
`(attestation.question(), attestation.attestor())`, and before you have a row,
`(QuestionId::from_question(&question)?, *attestor.id())`. Keyed by the question alone, a model, a person
and a function that all answer the same question would overwrite each other. Which of several
current answers to believe is a policy only your application can state; the library gives you the
kind of attestor and what each answer rests on, and never picks. You never parse an id: you
compute it from the live question and the live attestor, and compare text.

That key misses after a bump (the new attestor has a new id), which is right: a miss means ask.
Old rows stay as history. To show the previous answer while the refresh runs you want a second
index, `(question, role)`: `Role` serializes, and `into_current` on the row it finds says
`AttestorChanged` and hands the old answer back. `examples/store.rs` is the whole of it in about
forty lines (both indexes, the refresh, no new API): copy it and keep the rows in your database.

```rust
use attest::{crate_name, Answer, Function, Question, QuestionId, Rejection, Stored};
use std::collections::HashMap;

#[derive(Question)]
#[question(kind = "example.word.v1", output = u64)]
struct Word(String);

let v1 = Function::new(crate_name!(), "len", "1", |w: &Word| Answer::Given(w.0.len() as u64))?;
let v2 = Function::new(crate_name!(), "len", "2", |w: &Word| Answer::Given(w.0.len() as u64))?;
let q = Word("lake".into());
let (question, role) = (QuestionId::from_question(&q)?.to_string(), serde_json::to_string(&v1.identity().role())?);

let mut by_attestor: HashMap<(String, String), String> = HashMap::new();
let mut by_role: HashMap<(String, String), String> = HashMap::new();
let row = serde_json::to_string(&v1.ask(&q)?)?;
by_attestor.insert((question.clone(), v1.id().to_string()), row.clone());
by_role.insert((question.clone(), role.clone()), row);

// After the bump the exact key misses, so ask; the role key still finds what to show meanwhile.
assert!(!by_attestor.contains_key(&(question.clone(), v2.id().to_string())));
let previous: Stored<u64> = serde_json::from_str(&by_role[&(question, role)])?;
match previous.into_current(&v2, &q) {
    Err(Rejection::AttestorChanged(old)) => assert_eq!(old.unverified(), &Answer::Given(4)),
    _ => unreachable!(),
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

What the rejections mean when you read a row back (a `Rejection` means *re-ask*, not *abort*:
it is deliberately not a `std::error::Error`, so `?` cannot end a refresh loop at the first
stale row. The compiler's complaint when you try is the stock "the trait bound
`Rejection<_>: std::error::Error` is not satisfied"; this is why. The row inside is boxed, so the
`Err` side of `into_current` stays small: it derefs to the `Stored`, and `*row` takes it out):

- `AttestorChanged`: this row was not given by the attestor you asked it through. Usually its
  prompt, model or version moved (reach it through the role index above); also what you get if you
  read a person's row through the model's reader.
- `BasisChanged { stored, lost, gained }`: same question, same attestor, but something it rests
  on moved. `lost` is what the row rested on that the question no longer does, `gained` is what the
  question rests on now: a dependency that moved appears once in each.
- `DifferentQuestion`: the row is about a different question than the one in your hand. Looked up by
  `(question, attestor)` it means your key and your row disagree, which is a bug. If you look rows
  up by your own record id, it is what an edited record looks like; treat that as "re-ask".

Reading can also fail outright, and that is deliberate: a format this library does not know, an
answer that no longer parses into your type, an answer that no longer matches its digest. These
are errors, never `AttestorChanged`, so you cannot re-ask everything by accident; decide yourself
whether an unreadable row means "re-ask".

An answer is a small typed fact. Put a large body in your own table and answer with its hash: asking
and recording cost time in proportion to the answer's size (about 4 ms per MiB in a release
build). The answer holds the decision and nothing that changes on every draw (see "Early cutoff").
Three things your answer type must do. Use `Vec`, `BTreeSet` or `BTreeMap` for a
collection, never a `HashSet`: serde cannot tell it from a `Vec`, and its order differs between
two builds of one value, so the digest would not match when the row is read back; a `HashSet` is
usually refused at record time and always unreliable. (A `HashMap` is fine: its entries are
sorted before they are digested.) Use `f64`, not `f32`, for a float: an integer is its value
(a row written as `u32` reads as `u128`), but `0.1f32` and `0.1f64` are different numbers, so a row
written as one is refused when read as the other. And add an optional field as
`#[serde(default, skip_serializing_if = "Option::is_none")]`, which keeps the old digests; without
the skip, every old row fails to read. A field marked `#[serde(skip)]` comes back reset, so the
write is refused while your `PartialEq` compares it (the derived one does). An answer type of
`serde_json::Value` is accepted and defeats the typed-facts rule; write the type.

## What a re-ask costs

Currency is equality of derivations, so some things you might expect to be free are not: a human
who agrees with the model still changes the role, so what rested on the model is re-asked; a
refusal reworded is a changed basis for what rests on it; bumping the label of a `Versioned`, or
a person's `guidelines`, makes everything that rests on it, or every label by that person, not
current; renaming the crate, a question's field, or the type of a derived value is a new
question. Every one of these fails safe (a re-ask, never a wrong answer).

## What goes in a question

A `QuestionId` is a hash of the question's content, so a question is a value, not a record: edit
the text and you have a different question with a different id, and nothing relates the two. If
your things have a stable identity and get edited, keep that identity in your own column and let
the library's id be "the content as of the last look".

Put in the question exactly what the attestor reads and nothing else. A question that carries
the whole recipe makes every typo fix a re-ask of the part that only reads the ingredients;
split it into the question for each attestor. Normalise spellings before you build the question,
and all of them: case (`"HTTP://X"` and `"http://x"` are different ids), whitespace (a trailing
space, two spaces for one), and Unicode form (`"é"` as one character and as `e` plus a combining
accent are different ids; pick one form, such as NFC, once, where the question is built). The
library hashes exactly the bytes it is given. A function's setting (a size limit, a threshold) is
a field of the question: two limits are two questions.

How a question is written down, so that it cannot be misread:

- **A question is a struct with named fields**, and the id has each field's *name* in it, ordered
  by name. Swapping what two fields mean (`from`/`to`) is a different question; reordering the
  fields in the source is not; renaming a field is a different question (a re-ask, never a wrong
  answer). A tuple type with two or more fields is refused, because its fields have no names; a
  one-field tuple type (`Sentence(String)`) is fine.
- **A plain value inside a question is `derive(Encode)`**, struct or enum, and it is written
  under its type's module path and name (and, for an enum, the variant's), so `Cents(500)` and
  `Dollars(500)`, or `usd::Money(500)` and `eur::Money(500)`, are two questions and an enum cannot
  be mistaken for a string. (Moving such a type to another module is therefore a new question: a
  re-ask, never a wrong answer.) A question itself is always a
  struct; an enum is a field of one. A generic question is fine: its type parameter carries its
  own name.
- **The kind** (`#[question(kind = "example.thing.v1", output = AnswerType)]`) names the question and its answer type. The fields already move
  the id when they change, so bump the version only when what a field *means* changes in a way
  the fields cannot show (you now put the lowercased text where you put the original). Start it
  with the name of the code that owns it (`billing.invoice.v1`): two questions with one kind and one
  field shape share an id, and Rust can only see that inside one module (a duplicate is a compile
  error there). Everywhere else nothing can see a clash, so a reviewer reads a new kind against the tree.
  The `output` type is not part of the id: if what it *means* changes while its JSON stays the same,
  bump the attestor's version (and the version of any table that stores the answer).
- **A collection is its type.** A `Vec` is ordered and keeps its repeats. A `BTreeSet<T>` is a set:
  order and repeats mean nothing, and it has already dropped them when you built it, so your
  function reads what the id hashed. A `BTreeMap<K, V>` is a set of pairs, and where repeats
  matter (two lines of flour are not one) it is the counted set, `BTreeMap<item, u64>`. There is no
  flag to put on a `Vec`: it used to be one, and the function was handed the `Vec` as built while
  the id ignored its order and repeats. A `HashSet` or `HashMap` is not encodable (its order
  differs between processes). A pair where which is which does not matter is a `BTreeSet` of two (or two
  plain fields your constructor orders and refuses to repeat). A set of answers is an `AnswerSet`.
- Integers are their value: a `u8` field and an `i64` field holding 5 are the same 5. Floats,
  `char` and times are not encodable; use an integer in a fixed unit or a string you normalised.

## Refreshing

The check order is: question, then attestor, then basis. A plan is a loop over your questions;
a refresh needs only a `Reader` for the checking and something that obtains an answer: a function's
`ask`, or your own model call followed by `record`. It works the same for every kind of attestor:

```rust
use attest::{crate_name, Answer, Attestation, Function, Question, QuestionId, RecordFailed, Reader, Stored};
use serde::{de::DeserializeOwned, Serialize};
use std::collections::HashMap;

fn refresh<Q: Question, A: Serialize + DeserializeOwned>(
    reader: &Reader<Q, A>,
    rows: &mut HashMap<String, String>,
    questions: &[Q],
    mut obtain: impl FnMut(&Q) -> Result<Attestation<Q, A>, RecordFailed>,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut asked = 0;
    for q in questions {
        let key = format!("{}/{}", QuestionId::from_question(q)?, reader.id());
        let current = match rows.get(&key).map(|json| serde_json::from_str::<Stored<A>>(json)) {
            Some(Ok(stored)) => match stored.into_current(reader, q) {
                Ok(_) => true,
                Err(why) => {
                    println!("re-asking: {why}");
                    false
                }
            },
            // Unreadable is its own case; here the policy is to re-ask, which is yours to choose.
            Some(Err(_)) | None => false,
        };
        if !current {
            rows.insert(key, serde_json::to_string(&obtain(q)?)?);
            asked += 1;
        }
    }
    Ok(asked)
}

#[derive(Question)]
#[question(kind = "example.sentence.v1", output = u64)]
struct Sentence(String);

let words = Function::new(crate_name!(), "word-count", "1", |s: &Sentence| {
    Answer::Given(s.0.split_whitespace().count() as u64)
})?;
let (mut rows, questions) = (HashMap::new(), [Sentence("a b c".into())]);
assert_eq!(refresh(&words, &mut rows, &questions, |q| words.ask(q))?, 1);
assert_eq!(refresh(&words, &mut rows, &questions, |q| words.ask(q))?, 0);
# Ok::<(), Box<dyn std::error::Error>>(())
```

For a model, `obtain` is your call followed by `model.record(q, answer)`; there is no async here, so
the loop that awaits is yours, and it is the same loop.

When an answer rests on another, the types force the order: the upstream's `Attestation` is what
goes into the dependent question, and you only hold one after you asked or after `into_current`
passed (against whichever reader you gave it: pass today's). Refresh the upstream, keep its attestation, build the dependent question from it, refresh
that.

## Explaining an id

An `AttestorId` is a hash. `identity()` returns what it was derived from, and `Identity`
serializes (never deserializes), so write one registry row per id and you can say later which
prompt it was, or diff two ids to see what changed. One value can be read back directly: `identity().prompt_digest()` is the text the owner passed as
`ModelConfig::prompt_digest`, exactly as passed (`Some` for every `model`; `None` for a function, a service and a human, which
have no prompt). A crate that stores answers keeps the digest of the prompt beside each row this way, so a NULL in its column
means "no prompt" and never "forgotten". `identity().parameter(key)` reads one entry of `ModelConfig::parameters` the same way.
It shows text that was already built and makes nothing: an `AttestorId` still cannot be made from text.

## A model is a draw

Asking the same model the same question twice can give two answers. Both are real attestations
with the same question and attestor ids; the library does not pick one. Compare them with
`answer_digest()`, and decide your own rule; anything resting on the one you did not keep will
report `BasisChanged` if it is checked against the other. Key `(question, attestor, answer_digest)`
if you want to keep both.

## Wire format

`{"format":"attest/1","question":"in1:..","attestor":"at1:..","basis":{"upstream":[{"path":"..","question":"in1:..","role":{"kind":"..","crate_name":"..","name":".."},"answer":"an1:..","refusal":"rd1:.."}],"state":[{"path":"..","name":"..","version":"..","value":"sv1:.."}]},"answer_digest":"an1:..","answer":{"given":..}}`
or `"answer":{"declined":{"detail":".."}}`; `refusal` appears only on a link to a refusal, and is the digest
of its words. Use a self-describing format (JSON,
CBOR, MessagePack with field names). Key order does not matter (a database JSON column that
reorders keys is fine). A reader accepts every format ever written; a writer emits only the
newest; an unknown format is an error, never "stale".

## What this does not stop

Rust cannot stop a determined caller from naming another crate, and this library does not
pretend to. The stamp of the writing crate (`CrateName`) and the seals that keep types derive-only
both go through one doc-hidden module, `__private`. This crate's `ci/check-hatch.sh` (copy it
into your CI) is a best-effort *text scan*: it fails on the literal word and on a `pub` item that hands out a `CrateName`.
It does not read generated code, so a build script that assembles the name at build time gets
past a scan of its source; a person reads any build script that writes source, as they would `unsafe`.
(A build script that sets the package name changes nothing: `crate_name!()` reads `module_path!()`.)

Also not stopped, and written down so nobody is surprised:

- Whoever holds an `Attestor<_, _>` can record anything in its name, including a model's
  answer under `Attestor::human` (the registry row then says `human`, which is only a label: no
  method returns a kind, so a rule such as "a person beats a model" has to be decided by which
  slot your code filled, never by reading an id). `Attestor::human` takes the labeller as a plain
  `&str` (people come from a table): a request-supplied string becomes a named person, so build
  it only in the code that has authenticated one. Keep every `Attestor` private to the code that
  really obtains the answer, and hand checking code a `Reader`.
- `CrateName` is a `Copy` value, so `pub const CRATE: CrateName = crate_name!();` hands every dependent
  crate the right to speak as yours. Write it private. `ci/check-hatch.sh` fails the build on a
  `pub` item of type `CrateName`.
- A `name` and `version` are declarations. Two function bodies under one name and version, two
  models under one `name`, or a changed prompt behind an unchanged identity are all served as
  current; the library cannot see them. The two strings of `function(crate_name, name, version, ..)`
  and of `human(crate_name, labeller, guidelines)` can be written in the wrong order and compile; the
  registry row shows it.
- An answer type with interior mutability (`RefCell<u64>`) passes the door and can be changed
  through a shared reference by a function that holds it: the same hole as a function reading a
  `static`, closed by the same promise. Answers are plain data.
- The answer type is not in the attestor id and newtypes serialize as what they hold. One build cannot
  answer a question in two types (`Q::Output` is one), but a later build that changes `Output` from `Cents`
  to `Dollars` and keeps the attestor's name and version reads a row written as `Cents(500)` as current
  `Dollars(500)`. An answer's meaning is part of the version you bump.
- An answer nested deeper than 128 levels is refused for good (the JSON reader's limit), and a
  `HashSet` answer is refused about half the time at the door and unreliable the rest: use a
  `Vec` or a `BTreeSet`.
- A function's `version` and a model's `parameters` are promises, like every version: nothing
  forces the version of the code that renders a question into a prompt into `parameters`.
- What an answer is about is checked against what the question says (`about = ...`), not whether it is
  the *right* answer to rest on: the expression is yours, and an `about` that names the wrong field of
  the right type is accepted. A bag of answers the question does not name is not checked at all (see
  "What an answer is about").
- A name that is a different spelling of another (a whole word in Cyrillic that looks like a Latin
  one) is a different, valid name: catching it takes a confusables table, which this crate does not keep.
- Whoever can write the table can claim any attestor and any basis: nothing signs a row.
