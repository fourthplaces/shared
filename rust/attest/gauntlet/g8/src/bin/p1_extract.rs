use attest::{origin, Answer, Attestation, Attestor, Function, Input, InputId, Model, Origin, Rejection, Stored, Upstream};
use g8::Db;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const ORIGIN: Origin = origin!();

// ---- questions ----
#[derive(Input)]
#[input(kind = "g8.page-extract.v1")]
struct ExtractQ { url: String, text: String }

#[derive(Input)]
#[input(kind = "g8.page-summary.v1")]
struct SummaryQ {
    url: String,
    text: String,
    #[input(upstream)]
    extraction: Attestation<ExtractQ, Extraction>,
}

#[derive(Input)]
#[input(kind = "g8.quote-check.v1")]
struct QuoteQ {
    text: String,
    #[input(upstream)]
    extraction: Attestation<ExtractQ, Extraction>,
}

#[derive(Input)]
#[input(kind = "g8.statement-label.v1")]
struct LabelQ { url: String, statement: String }

#[derive(Input)]
#[input(kind = "g8.human-summary.v1")]
struct HumanSummaryQ { url: String, text: String }

#[derive(Input)]
#[input(kind = "g8.final-summary.v1")]
struct FinalQ {
    url: String,
    #[input(upstream)]
    model: Attestation<SummaryQ, String>,
    #[input(upstream)]
    person: Option<Attestation<HumanSummaryQ, String>>,
}

// ---- answers ----
#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone, Debug)]
enum Kind { Claim, Event, Offer, Ask }
#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone, Debug)]
struct Statement { text: String, kind: Kind, quote: String }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
struct Extraction { statements: BTreeSet<Statement> }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
enum Verdict { Good, Bad, NotAStatement }

// ---- attestors ----
const EXTRACT_PROMPT_V1: &str = "Extract each distinct statement the page makes.";
const EXTRACT_PROMPT_V2: &str = "Extract each distinct statement the page makes. Quote verbatim.";
const EXTRACT_SCHEMA: &str = r#"{"statements":[{"text":"string","kind":"claim|event|offer|ask","quote":"string"}]}"#;
const SUMMARY_PROMPT_V1: &str = "Summarise the page in two sentences from these statements.";
const SUMMARY_PROMPT_V2: &str = "Summarise the page in one sentence from these statements.";

fn extractor(prompt: &'static str, model: &str) -> Attestor<ExtractQ, Extraction> {
    Attestor::model(ORIGIN, Model {
        name: "statement-extractor", model, prompt, schema: EXTRACT_SCHEMA,
        params: &[("temperature", "0"), ("render", "r3"), ("parse", "p2")],
    }).unwrap()
}
fn summariser(prompt: &'static str) -> Attestor<SummaryQ, String> {
    Attestor::model(ORIGIN, Model { name: "page-summariser", model: "sum-model-2026-05-01", prompt, schema: "text", params: &[("temperature", "0.2")] }).unwrap()
}
fn verbatim(version: &str) -> Function<QuoteQ, u64> {
    Function::new(ORIGIN, "verbatim-permille", version, |q: &QuoteQ| match q.extraction.given() {
        None => Answer::NotGiven { detail: "no extraction".into() },
        Some(e) if e.statements.is_empty() => Answer::NotGiven { detail: "empty".into() },
        Some(e) => {
            let hit = e.statements.iter().filter(|s| q.text.contains(&s.quote)).count() as u64;
            Answer::Given(hit * 1000 / e.statements.len() as u64)
        }
    }).unwrap()
}
fn picker() -> Function<FinalQ, String> {
    Function::new(ORIGIN, "pick-summary", "1", |q: &FinalQ| {
        // policy: a person's summary beats the model's
        match q.person.as_ref().and_then(|p| p.given()).or(q.model.given()) {
            Some(s) => Answer::Given(s.clone()),
            None => Answer::NotGiven { detail: "no summary".into() },
        }
    }).unwrap()
}

// ---- stub world ----
const PAGE: &str = "Hope Pantry opens Saturday at 9. Volunteers needed for sorting. The city says rents rose 4%.";
fn stub_extract(variant: u8) -> Extraction {
    let mut s = BTreeSet::new();
    s.insert(Statement { text: "Hope Pantry opens Saturday 9am".into(), kind: Kind::Event, quote: "Hope Pantry opens Saturday at 9".into() });
    s.insert(Statement { text: "Volunteers needed".into(), kind: Kind::Ask, quote: "Volunteers needed for sorting".into() });
    if variant == 0 { s.insert(Statement { text: "Rents rose 4%".into(), kind: Kind::Claim, quote: "rents rose 4%".into() }); }
    if variant == 2 { s.insert(Statement { text: "Rents rose".into(), kind: Kind::Claim, quote: "rents ROSE".into() }); }
    Extraction { statements: s }
}
fn stub_summary(e: &Extraction) -> String { format!("Page has {} statements.", e.statements.len()) }

fn main() {
    let path = "/tmp/never-used"; let _ = path;
    let out = format!("{}/p1.json", std::env::var("CARGO_TARGET_DIR").unwrap());
    let mut db = Db::default();
    let url = "https://hope.example/".to_string();

    // ---------- round 1 ----------
    let ex1 = extractor(EXTRACT_PROMPT_V1, "ext-model-2026-06-01");
    let sum1 = summariser(SUMMARY_PROMPT_V1);
    let vc1 = verbatim("1");
    let ana: Attestor<LabelQ, Verdict> = Attestor::human(ORIGIN, "ana", "guide-2026-09").unwrap();
    let ana_sum: Attestor<HumanSummaryQ, String> = Attestor::human(ORIGIN, "ana", "guide-2026-09").unwrap();
    let pick = picker();

    let eq = ExtractQ { url: url.clone(), text: PAGE.into() };
    let e1 = ex1.record(&eq, Answer::Given(stub_extract(0))).unwrap();
    db.put(&e1, &ex1);
    let sq = SummaryQ { url: url.clone(), text: PAGE.into(), extraction: e1.clone() };
    let s1 = sum1.record(&sq, Answer::Given(stub_summary(e1.given().unwrap()))).unwrap();
    db.put(&s1, &sum1);
    let qq = QuoteQ { text: PAGE.into(), extraction: e1.clone() };
    let v1 = vc1.ask(&qq).unwrap();
    println!("verbatim permille v1 = {:?}", v1.given());
    db.put(&v1, &vc1);
    let lq = LabelQ { url: url.clone(), statement: "Rents rose 4%".into() };
    let l1 = ana.record(&lq, Answer::Given(Verdict::Bad)).unwrap();
    db.put(&l1, &ana);
    let hq = HumanSummaryQ { url: url.clone(), text: PAGE.into() };
    let h1 = ana_sum.record(&hq, Answer::Given("A pantry opens; volunteers needed.".into())).unwrap();
    db.put(&h1, &ana_sum);
    let fq = FinalQ { url: url.clone(), model: s1.clone(), person: Some(h1.clone()) };
    let f1 = pick.ask(&fq).unwrap();
    println!("final = {:?}", f1.given());
    db.put(&f1, &pick);
    // a final that has no person
    let fq_np = FinalQ { url: url.clone(), model: s1.clone(), person: None };
    println!("final(no person) id differs from final(person)? {}", InputId::of(&fq_np) != InputId::of(&fq));
    println!("id(summary with e1) == id(summary with same extraction re-recorded)? checked below");

    // ---------- store as JSON, read back in a "new process" ----------
    db.save(&out);
    let db = Db::load(&out);
    println!("rows: {}, registry: {}", db.by_attestor.len(), db.registry.len());
    let reread = db.current(&*ex1, &eq, "extract").unwrap();
    println!("reread extraction current: {}", reread.is_some());
    let e1 = reread.unwrap();

    // ---------- change 1: prompt bump, same words (early cutoff) ----------
    println!("\n== extractor prompt v2, SAME statements, different draw order irrelevant (set) ==");
    let ex2 = extractor(EXTRACT_PROMPT_V2, "ext-model-2026-06-01");
    assert!(db.current(&ex2, &eq, "extract v2").unwrap().is_none());
    let mut db2 = Db::load(&out);
    let e2 = ex2.record(&eq, Answer::Given(stub_extract(0))).unwrap();
    db2.put(&e2, &ex2);
    println!("same answer digest: {}", e2.answer_digest() == e1.answer_digest());
    let sq2 = SummaryQ { url: url.clone(), text: PAGE.into(), extraction: e2.clone() };
    println!("summary question id unchanged: {}", InputId::of(&sq2) == InputId::of(&sq));
    println!("summary current: {}", db2.current(&*sum1, &sq2, "summary").unwrap().is_some());
    let qq2 = QuoteQ { text: PAGE.into(), extraction: e2.clone() };
    println!("verbatim current: {}", db2.current(&vc1, &qq2, "verbatim").unwrap().is_some());

    // ---------- change 2: prompt bump, different words ----------
    println!("\n== extractor prompt v2, DIFFERENT statements ==");
    let e3 = ex2.record(&eq, Answer::Given(stub_extract(2))).unwrap();
    let sq3 = SummaryQ { url: url.clone(), text: PAGE.into(), extraction: e3.clone() };
    println!("summary current: {}", db2.current(&*sum1, &sq3, "summary").unwrap().is_some());
    let qq3 = QuoteQ { text: PAGE.into(), extraction: e3.clone() };
    println!("verbatim current: {}", db2.current(&vc1, &qq3, "verbatim").unwrap().is_some());
    // the final row rests on s1 (old); a new final question rests on a new summary
    println!("human label current (rests on nothing): {}", db2.current(&*ana, &lq, "label").unwrap().is_some());
    println!("human summary current: {}", db2.current(&*ana_sum, &hq, "human-summary").unwrap().is_some());

    // ---------- change 3: summariser prompt bump, extraction untouched ----------
    println!("\n== summariser prompt v2 ==");
    let sum2 = summariser(SUMMARY_PROMPT_V2);
    println!("summary under v2 current: {}", db.current(&sum2, &sq, "summary v2").unwrap().is_some());
    println!("extraction still current: {}", db.current(&*ex1, &eq, "extract v1").unwrap().is_some());
    // ... and the final answer rests on the summary's WORDS, so if v2 says other words, final moves
    let s2 = sum2.record(&sq, Answer::Given("A pantry and a rent claim.".into())).unwrap();
    let fq2 = FinalQ { url: url.clone(), model: s2.clone(), person: Some(h1.clone()) };
    println!("final (person wins) current although summary words changed: {}", db.current(&pick, &fq2, "final").unwrap().is_some());
    let fq3 = FinalQ { url: url.clone(), model: s2.clone(), person: None };
    println!("final (no person) current: {}", db.current(&pick, &fq3, "final no person").unwrap().is_some());

    // ---------- change 4: function version bumps ----------
    println!("\n== verbatim v2 ==");
    let vc2 = verbatim("2");
    println!("verbatim v2 current: {}", db.current(&vc2, &qq, "verbatim v2").unwrap().is_some());
    // ---------- change 5: human guidelines bump ----------
    let ana2: Attestor<LabelQ, Verdict> = Attestor::human(ORIGIN, "ana", "guide-2026-10").unwrap();
    println!("label under new guidelines current: {}", db.current(&ana2, &lq, "label g2").unwrap().is_some());
    // ---------- change 6: a model served by a different dated snapshot ----------
    let ex3 = extractor(EXTRACT_PROMPT_V1, "ext-model-2026-09-01");
    println!("extraction under new model snapshot current: {}", db.current(&ex3, &eq, "extract snap").unwrap().is_some());
    // ---------- change 7: edited page text is a different question ----------
    let eq_edit = ExtractQ { url: url.clone(), text: format!("{PAGE} ") };
    println!("trailing space = same question? {}", InputId::of(&eq_edit) == InputId::of(&eq));

    // ---------- hole probes ----------
    println!("\n== probes ==");
    // (a) body changed under same name+version
    let vc1b = Function::new(ORIGIN, "verbatim-permille", "1", |_q: &QuoteQ| Answer::Given(0u64)).unwrap();
    println!("function body changed, version same: id equal = {}", vc1b.id() == vc1.id());
    println!("  served as current: {}", db.current(&vc1b, &qq, "verbatim body-changed").unwrap().is_some());
    // (b) old row, answer type grows a field
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct StatementNew { text: String, kind: Kind, quote: String, confidence: u64 }
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct ExtractionNew { statements: BTreeSet<Vec<u8>> }
    let _ = (std::marker::PhantomData::<StatementNew>, std::marker::PhantomData::<ExtractionNew>);
    // read an old row as the grown answer type
    #[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug, PartialOrd, Ord)]
    struct Statement2 { text: String, kind: Kind, quote: String, confidence: u64 }
    #[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
    struct Extraction2 { statements: BTreeSet<Statement2> }
    let row = db.by_attestor.get(&format!("{}/{}", InputId::of(&eq), ex1.id())).unwrap();
    match serde_json::from_str::<Stored<Extraction2>>(row) { Ok(_) => println!("old row read as grown type: OK"), Err(e) => println!("old row read as grown type: ERROR (loud): {e}") }
    // (c) a stored row read through the wrong attestor
    match Stored::<Extraction>::deserialize(&mut serde_json::Deserializer::from_str(row)).unwrap().into_current(&*ex2, &eq) {
        Err(Rejection::AttestorChanged(_)) => println!("row via ex2 reader: AttestorChanged (good)"),
        other => println!("row via ex2 reader: {:?}", other.is_ok()),
    }
    // (d) forged edit of the row's answer
    let tampered = row.replacen("Hope Pantry opens Saturday 9am", "Hope Pantry opens Sunday 9am", 1);
    match serde_json::from_str::<Stored<Extraction>>(&tampered) { Ok(_) => println!("tampered row accepted!!"), Err(e) => println!("tampered row refused: {e}") }
    // (e) Upstream handle vs Attestation: other_question
    let up: Upstream<ExtractQ, Extraction> = e1.other_question();
    let _ = up;
    // (f) registry answers "which prompt was that?"
    let id = ex1.id().to_string();
    println!("registry for {}: {}", &id[..12], db.registry.get(&id).unwrap());

    // (g) NotGiven: two different details, one digest; downstream stays current
    let ng_a = ex1.record(&eq, Answer::NotGiven { detail: "reply was not JSON".into() }).unwrap();
    let ng_b = ex1.record(&eq, Answer::NotGiven { detail: "refused: login wall".into() }).unwrap();
    println!("NotGiven digests equal despite different detail: {}", ng_a.answer_digest() == ng_b.answer_digest());
    let sq_ng = SummaryQ { url: url.clone(), text: PAGE.into(), extraction: ng_a.clone() };
    let sum_ng = sum1.record(&sq_ng, Answer::NotGiven { detail: "no statements".into() }).unwrap();
    let mut db3 = Db::default(); db3.put(&sum_ng, &sum1);
    let sq_ng_b = SummaryQ { url: url.clone(), text: PAGE.into(), extraction: ng_b.clone() };
    println!("summary resting on NotGiven(a) is current against NotGiven(b): {}", db3.current(&*sum1, &sq_ng_b, "ng").unwrap().is_some());
    // (h) a Given(empty) is not a NotGiven
    let empty = ex1.record(&eq, Answer::Given(Extraction { statements: BTreeSet::new() })).unwrap();
    println!("Given(empty) digest == NotGiven digest: {}", empty.answer_digest() == ng_a.answer_digest());
    // (i) same attestor, second draw with other words: the other draw's dependants are BasisChanged
    let draw2 = ex1.record(&eq, Answer::Given(stub_extract(1))).unwrap();
    let sq_d2 = SummaryQ { url: url.clone(), text: PAGE.into(), extraction: draw2 };
    println!("summary vs second draw current: {}", db.current(&*sum1, &sq_d2, "draw2").unwrap().is_some());
    // (j) answer enum variant renamed to mean something else, same attestor identity
    #[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone, Debug)]
    enum KindB { Claim, #[serde(rename = "Event")] Appointment, Offer, Ask }
    #[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone, Debug)]
    struct StatementB { text: String, kind: KindB, quote: String }
    #[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
    struct ExtractionB { statements: BTreeSet<StatementB> }
    let exb: Attestor<ExtractQ, ExtractionB> = Attestor::model(ORIGIN, Model {
        name: "statement-extractor", model: "ext-model-2026-06-01", prompt: EXTRACT_PROMPT_V1, schema: EXTRACT_SCHEMA,
        params: &[("temperature", "0"), ("render", "r3"), ("parse", "p2")] }).unwrap();
    println!("answer type changed, attestor id equal: {}", exb.id() == ex1.id());
    println!("  old row current under new answer type: {}", db.current(&*exb, &eq, "answer-type").unwrap().is_some());
}
