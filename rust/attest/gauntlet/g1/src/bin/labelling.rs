//! ML data labelling: model pre-labels, human review, final adjudication.
use attest::{crate_name, Answer, Attestation, Attestor, Function, Question, ModelConfig, CrateName, Rejection, Stored, Versioned};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const CRATE: CrateName = crate_name!();

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Label { Cat, Dog, Other }

// the item to label: normalised text caption + content hash of image (in my own table)
#[derive(Question, Clone)]
#[question(kind = "g1.labelling.item.v1", output = Label)]
struct Item {
    image_hash: String,
    caption: String,
    source_tags: BTreeSet<String>,
}

// The same item asked for a label AND a confidence. A question names its answer type, so this is a question of its own.
#[derive(Question, Clone)]
#[question(kind = "g1.labelling.item-conf.v1", output = Pre)]
struct ItemConf {
    image_hash: String,
    caption: String,
    source_tags: BTreeSet<String>,
}

// Human review of the model's prelabel: rests on what the model said.
#[derive(Question)]
#[question(kind = "g1.labelling.review.v1", output = Label)]
struct Review {
    item: Item,
    #[question(upstream, about = self.item)]
    prelabel: Attestation<Item, Label>,
}

// Quality gate (function): threshold is in the question.
#[derive(Question)]
#[question(kind = "g1.labelling.quality.v1", output = bool)]
struct Quality { caption: String, min_words: u64 }

// Final label: rests on the model's draw AND the human review. The function reads both -> hold whole attestations.
#[derive(Question)]
#[question(kind = "g1.labelling.final.v1", output = Label)]
struct FinalLabel {
    item: Item,
    #[question(upstream, about = self.item)]
    model: Attestation<Item, Label>,
    // the human reviewed THIS model draw: the question is named from the draw held beside it
    #[question(upstream, about = Review { item: self.item.clone(), prelabel: self.model.clone() })]
    human: Attestation<Review, Label>,
    #[question(state)]
    taxonomy: Versioned<&'static str>,
}

const PROMPT: &str = "Label the image caption as cat, dog or other.";
fn model(prompt_epoch: &'static str) -> Attestor<Item, Label> {
    Attestor::model(CRATE, ModelConfig {
        name: "prelabel",
        model: "vision-lm-2026-05-01",
        prompt: PROMPT,
        schema: r#"{"enum":["cat","dog","other"]}"#,
        prompt_digest: "d", parameters: &[("temperature", "0"), ("epoch", prompt_epoch)],
    }).unwrap()
}
fn reviewer(guidelines: &'static str) -> Attestor<Review, Label> {
    Attestor::human(CRATE, "annotator:ana", guidelines).unwrap()
}
fn quality() -> Function<Quality, bool> {
    Function::new(CRATE, "caption-quality", "1", |q: &Quality| {
        Answer::Given(q.caption.split_whitespace().count() as u64 >= q.min_words)
    }).unwrap()
}
fn adjudicator(version: &'static str) -> Function<FinalLabel, Label> {
    Function::new(CRATE, "adjudicate", version, |f: &FinalLabel| {
        match (f.human.given(), f.model.given()) {
            (Some(h), _) => Answer::Given(h.clone()),
            (None, Some(m)) => Answer::Given(m.clone()),
            _ => Answer::Declined { detail: "neither".into() },
        }
    }).unwrap()
}

fn item() -> Item { Item { image_hash: "sha256:abc".into(), caption: "a fluffy thing on a sofa".into(), source_tags: ["pets".to_string(), "indoor".to_string()].into_iter().collect() } }
fn tax(t: &'static str) -> Versioned<&'static str> { Versioned::new("taxonomy", "2026-10", t).unwrap() }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut store: BTreeMap<String, String> = BTreeMap::new(); // key "question/attestor"
    let put = |s: &mut BTreeMap<String,String>, k: String, v: String| { s.insert(k, v); };

    let m = model("1");
    let it = item();
    let pre = m.record(&it, Answer::Given(Label::Cat))?;
    put(&mut store, format!("{}/{}", pre.question(), pre.attestor()), serde_json::to_string(&pre)?);

    let ana = reviewer("guide-v1");
    let review_q = Review { item: it.clone(), prelabel: pre.clone() };
    let human = ana.record(&review_q, Answer::Given(Label::Dog))?;
    put(&mut store, format!("{}/{}", human.question(), human.attestor()), serde_json::to_string(&human)?);

    let q = quality();
    let qa = q.ask(&Quality { caption: it.caption.clone(), min_words: 3 })?;
    println!("quality: {:?}", qa.given());

    let adj = adjudicator("1");
    let fin_q = FinalLabel { item: it.clone(), model: pre.clone(), human: human.clone(), taxonomy: tax("pets-v1") };
    let fin = adj.ask(&fin_q)?;
    println!("final = {:?}", fin.given());
    put(&mut store, format!("{}/{}", fin.question(), fin.attestor()), serde_json::to_string(&fin)?);
    println!("rows: {}", store.len());

    // 1. NOT stale: source_tags reordered
    let mut it2 = it.clone(); it2.source_tags = ["indoor".to_string(), "pets".to_string(), "pets".to_string()].into_iter().collect();
    println!("same id after tag reorder: {}", attest::QuestionId::from_question(&it)? == attest::QuestionId::from_question(&it2)?);

    // 2. bump the model's epoch, model says same thing => human review unaffected? (early cutoff)
    let m2 = model("2");
    let pre2 = m2.record(&it, Answer::Given(Label::Cat))?;
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", pre.question(), pre.attestor())])?;
    println!("old prelabel under new model: {}", match stored.into_current(&m2, &it) { Ok(_)=>"current".into(), Err(e)=>format!("{e}") });
    let review_q2 = Review { item: it.clone(), prelabel: pre2.clone() };
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", human.question(), human.attestor())])?;
    println!("human review after model bump, same words: {}", match stored.into_current(&ana, &review_q2) { Ok(_)=>"current".into(), Err(e)=>format!("{e}") });

    // 3. model says something different: review stale, final stale
    let pre3 = m2.record(&it, Answer::Given(Label::Other))?;
    let review_q3 = Review { item: it.clone(), prelabel: pre3.clone() };
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", human.question(), human.attestor())])?;
    println!("human review after model changed mind: {}", match stored.into_current(&ana, &review_q3) { Ok(_)=>"current".into(), Err(e)=>format!("{e}") });

    // 4. final label rests on model + human + taxonomy; model re-draw changes digest
    let fin_q3 = FinalLabel { item: it.clone(), model: pre3.clone(), human: human.clone(), taxonomy: tax("pets-v1") };
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", fin.question(), fin.attestor())])?;
    println!("final after model changed mind: {}", match stored.into_current(&adj, &fin_q3) { Ok(_)=>"current".into(), Err(e)=>format!("{e}") });
    // final with same model words as before but via new model attestation
    let fin_q2 = FinalLabel { item: it.clone(), model: pre2.clone(), human: human.clone(), taxonomy: tax("pets-v1") };
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", fin.question(), fin.attestor())])?;
    println!("final after model bump same words: {}", match stored.into_current(&adj, &fin_q2) { Ok(_)=>"current".into(), Err(e)=>format!("{e}") });
    // the question id of the final changed? the Attestation is in question
    println!("final question ids equal across model bump? {}", attest::QuestionId::from_question(&fin_q)? == attest::QuestionId::from_question(&fin_q2)?);
    // taxonomy text edit with same label
    let fin_qt = FinalLabel { taxonomy: tax("pets-v2"), ..fin_q.clone_hack() };
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", fin.question(), fin.attestor())])?;
    println!("final after taxonomy edit: {}", match stored.into_current(&adj, &fin_qt) { Ok(_)=>"current".into(), Err(e)=>format!("{e}") });

    // 5. guidelines bump
    let ana2 = reviewer("guide-v2");
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", human.question(), human.attestor())])?;
    println!("review under guide-v2: {}", match stored.into_current(&ana2, &review_q) { Ok(_)=>"current".into(), Err(Rejection::AttestorChanged(_))=>"AttestorChanged".into(), Err(e)=>format!("{e}") });

    // 6. adjudicator version bump
    let adj2 = adjudicator("2");
    let stored: Stored<Label> = serde_json::from_str(&store[&format!("{}/{}", fin.question(), fin.attestor())])?;
    println!("final under adjudicate v2: {}", match stored.into_current(&adj2, &fin_q) { Ok(_)=>"current".into(), Err(Rejection::AttestorChanged(_))=>"AttestorChanged".into(), Err(e)=>format!("{e}") });
    // 7. THE HOLE (gauntlet bug B): answers about ANOTHER item held in this item's questions. Before: asked without complaint.
    let other = Item { caption: "a barking thing at the door".into(), ..it.clone() };
    let pre_other = m.record(&other, Answer::Given(Label::Dog))?;
    println!("review of this item resting on another item's prelabel: {}", no_id(attest::QuestionId::from_question(&Review { item: it.clone(), prelabel: pre_other.clone() })));
    let human_other = ana.record(&Review { item: other.clone(), prelabel: pre_other.clone() }, Answer::Given(Label::Dog))?;
    println!("final of this item resting on another item's review: {}", no_id(attest::QuestionId::from_question(&FinalLabel { item: it.clone(), model: pre.clone(), human: human_other, taxonomy: tax("pets-v1") })));
    extras()?;
    Ok(())
}
fn no_id<T>(r: Result<T, attest::WrongQuestion>) -> String { match r { Ok(_) => "ACCEPTED (served as a normal row)".into(), Err(e) => format!("REFUSED, no id: {e}") } }
trait CloneHack { fn clone_hack(&self) -> Self; }
impl CloneHack for FinalLabel { fn clone_hack(&self) -> Self { FinalLabel { item: self.item.clone(), model: self.model.clone(), human: self.human.clone(), taxonomy: self.taxonomy.clone() } } }

// ---- extras: independent human decision, 2-annotator vote, confidence in the answer, unicode, refusals ----
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pre { label: Label, confidence: f64 }

#[derive(Question)]
#[question(kind = "g1.labelling.vote.v1", output = Label)]
struct Vote {
    item: Item,
    #[question(upstream, about = self.item)]
    ana: Attestation<Item, Label>,
    #[question(upstream, about = self.item)]
    bo: Attestation<Item, Label>,
}

fn show<Q: Question, T: serde::Serialize + serde::de::DeserializeOwned>(tag: &str, row: &str, r: &attest::Reader<Q, T>, q: &Q) {
    let stored: Stored<T> = serde_json::from_str(row).unwrap();
    println!("{tag}: {}", match stored.into_current(r, q) { Ok(_) => "current".to_string(), Err(e) => format!("{e}") });
}

fn extras() -> Result<(), Box<dyn std::error::Error>> {
    println!("---- extras");
    let it = item();
    // independent human decision on the item itself: rests on nothing
    let ana: Attestor<Item, Label> = Attestor::human(CRATE, "annotator:ana", "guide-v1")?;
    let bo: Attestor<Item, Label> = Attestor::human(CRATE, "annotator:bo", "guide-v1")?;
    let a = ana.record(&it, Answer::Given(Label::Dog))?;
    let b = bo.record(&it, Answer::Given(Label::Dog))?;
    // model redraw never touches the human row
    let m = model("1");
    let _ = m.record(&it, Answer::Given(Label::Cat))?;
    let row_a = serde_json::to_string(&a)?;
    show("independent human row after model redraw", &row_a, &ana, &it);
    // read ana's row through bo's reader
    show("ana's row through bo's reader", &row_a, &bo, &it);
    // read ana's row through the MODEL's reader
    show("ana's row through the model's reader", &row_a, &m, &it);

    // vote composite of the two humans, rests on both
    let panel = Function::new(CRATE, "panel-vote", "unanimous-1", |v: &Vote| match (v.ana.given(), v.bo.given()) {
        (Some(x), Some(y)) if x == y => Answer::Given(x.clone()),
        _ => Answer::Declined { detail: "the annotators do not agree".into() },
    })?;
    let vq = Vote { item: it.clone(), ana: a.clone(), bo: b.clone() };
    let v = panel.ask(&vq)?;
    let row_v = serde_json::to_string(&v)?;
    show("vote, nothing moved", &row_v, &panel, &vq);
    let b2 = bo.record(&it, Answer::Given(Label::Cat))?;
    let vq2 = Vote { item: it.clone(), ana: a.clone(), bo: b2 };
    show("vote after bo changed mind", &row_v, &panel, &vq2);
    // swap ana and bo (both Dog): is that stale? they are different roles/fields
    let vq3 = Vote { item: it.clone(), ana: b.clone(), bo: a.clone() };
    show("vote with the two annotators' attestations swapped into the fields", &row_v, &panel, &vq3);
    // WRONG ANSWER CHECK: put ana's attestation in both slots
    let vq4 = Vote { item: it.clone(), ana: a.clone(), bo: a.clone() };
    show("vote with ana in both slots (bo never said it)", &row_v, &panel, &vq4);

    // confidence inside the answer => every re-draw is a basis change
    let it_conf = ItemConf { image_hash: it.image_hash.clone(), caption: it.caption.clone(), source_tags: it.source_tags.clone() };
    let m_conf: Attestor<ItemConf, Pre> = Attestor::model(CRATE, ModelConfig { name: "prelabel-conf", model: "vision-lm-2026-05-01", prompt: PROMPT, schema: "json", prompt_digest: "d", parameters: &[("temperature","0.7")] })?;
    #[derive(Question)]
    #[question(kind = "g1.labelling.review2.v1", output = Label)]
    struct Review2 { item: ItemConf, #[question(upstream, about = self.item)] pre: Attestation<ItemConf, Pre> }
    let p1 = m_conf.record(&it_conf, Answer::Given(Pre { label: Label::Cat, confidence: 0.91 }))?;
    let p2 = m_conf.record(&it_conf, Answer::Given(Pre { label: Label::Cat, confidence: 0.92 }))?;
    let rev: Attestor<Review2, Label> = Attestor::human(CRATE, "annotator:ana", "guide-v1")?;
    let r1q = Review2 { item: it_conf.clone(), pre: p1.clone() };
    let r1 = rev.record(&r1q, Answer::Given(Label::Cat))?;
    let r2q = Review2 { item: it_conf.clone(), pre: p2.clone() };
    show("review after model redraw, same label, confidence .91 -> .92", &serde_json::to_string(&r1)?, &rev, &r2q);

    // refusal: Declined with different detail text
    let refuse1 = m.record(&it, Answer::Declined { detail: "content policy".into() })?;
    let refuse2 = m.record(&it, Answer::Declined { detail: "timeout-ish refusal".into() })?;
    println!("Declined digests equal across different detail: {}", refuse1.answer_digest() == refuse2.answer_digest());
    // but a Declined is not the same as Given
    println!("Declined vs Given digests differ: {}", refuse1.answer_digest() != a.answer_digest());

    // unicode: NFC vs NFD caption are different questions
    let nfc = Item { caption: "caf\u{e9}".into(), ..it.clone() };
    let nfd = Item { caption: "cafe\u{301}".into(), ..it.clone() };
    println!("NFC vs NFD same id: {}", attest::QuestionId::from_question(&nfc).unwrap() == attest::QuestionId::from_question(&nfd).unwrap());
    // edited item: person's row is about the old text
    let edited = Item { caption: it.caption.replace("fluffy", "fluffly"), ..it.clone() };
    show("ana's row, caption typo fixed", &row_a, &ana, &edited);
    // write to file and read back
    let path = std::env::temp_dir().join("g1_labelling_rows.json");
    std::fs::write(&path, serde_json::to_string_pretty(&vec![serde_json::to_value(&a)?, serde_json::to_value(&v)?])?)?;
    let back: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    let st: Stored<Label> = serde_json::from_value(back[0].clone())?;
    println!("file round trip: {}", st.into_current(&ana, &it).is_ok());
    Ok(())
}
