//! Content moderation with appeals.
use attest::{
    crate_name, Answer, Attestation, Attestor, AnswerDigest, AttestorId, Encode, Function, Question, QuestionId, ModelConfig, CrateName,
    Rejection, Stored, Versioned,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use attest::AnswerSet;

const CRATE: CrateName = crate_name!();

#[derive(Question, Clone)]
#[question(kind = "modq.post.v1", output = Label)]
struct Post {
    text: String,
    tags: BTreeSet<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum Label {
    Safe,
    Spam,
    Hate,
    NeedsHuman,
}

#[derive(Encode, Clone)]
struct Blocklist {
    domains: BTreeSet<String>,
}

// Function decider: which blocklisted domains appear in the text. The blocklist is outside state.
#[derive(Question, Clone)]
#[question(kind = "modq.domains.v1", output = BTreeSet<String>)]
struct DomainScan {
    text: String,
    #[question(state)]
    blocklist: Versioned<Blocklist>,
}

fn scan(q: &DomainScan) -> Answer<BTreeSet<String>> {
    let hits: BTreeSet<String> = q
        .blocklist
        .value()
        .domains
        .iter()
        .filter(|d| q.text.contains(d.as_str()))
        .cloned()
        .collect();
    Answer::Given(hits)
}

// The decision: rests on the model label and on the domain scan. Reads both -> holds whole Attestations.
#[derive(Question, Clone)]
#[question(kind = "modq.decision.v1", output = Action)]
struct DecisionQ {
    post: Post,
    #[question(upstream, about = self.post)]
    label: Attestation<Post, Label>,
    #[question(upstream, about = DomainScan::named(self.post.text.clone()))]
    domains: Attestation<DomainScan, BTreeSet<String>>,
    #[question(state)]
    policy: Versioned<&'static str>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum Action {
    Allow,
    Remove { reason: String },
    Escalate,
}

fn decide(q: &DecisionQ) -> Answer<Action> {
    let hits = q.domains.given();
    let label = q.label.given();
    match (label, hits) {
        (_, Some(h)) if !h.is_empty() => Answer::Given(Action::Remove { reason: "blocklisted domain".into() }),
        (Some(Label::Spam), _) | (Some(Label::Hate), _) => Answer::Given(Action::Remove { reason: "model label".into() }),
        (Some(Label::NeedsHuman), _) => Answer::Given(Action::Escalate),
        (Some(Label::Safe), _) => Answer::Given(Action::Allow),
        (None, _) => Answer::Declined { detail: "no label".into() },
    }
}

// Appeal: a person rules on a specific decision.
#[derive(Question, Clone)]
#[question(kind = "modq.appeal.v1", output = Ruling)]
struct AppealQ {
    of_input: QuestionId,
    of_attestor: AttestorId,
    of_answer: AnswerDigest,
    #[question(upstream, about = self.of_input)]
    decision: Attestation<DecisionQ, Action>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum Ruling {
    Upheld,
    Overturned,
}

// Adjudication is itself an answer: rests on decision and (maybe) appeal.
#[derive(Question)]
#[question(kind = "modq.final.v1", output = Action)]
struct FinalQ {
    post: Post,
    // the decision's question is named by its own fields (`DecisionQ::named(post)`), not built from the label and the scan it rests on
    #[question(upstream, about = DecisionQ::named(self.post.clone()))]
    decision: Attestation<DecisionQ, Action>,
    // the appeal must be the appeal OF THIS decision answer: built from the decision held beside it
    #[question(upstream, about = AppealQ { of_input: *self.decision.question(), of_attestor: *self.decision.attestor(), of_answer: *self.decision.answer_digest(), decision: self.decision.clone() })]
    appeal: Option<Attestation<AppealQ, Ruling>>,
}

fn finalize(q: &FinalQ) -> Answer<Action> {
    if let Some(a) = &q.appeal {
        if a.given() == Some(&Ruling::Overturned) {
            return Answer::Given(Action::Allow);
        }
    }
    match q.decision.given() {
        Some(a) => Answer::Given(a.clone()),
        None => Answer::Declined { detail: "no decision".into() },
    }
}

fn model(prompt: &'static str, epoch: &'static str) -> Attestor<Post, Label> {
    Attestor::model(
        CRATE,
        ModelConfig {
            name: "mod-classifier",
            model: "stub-model-2026-09-01",
            prompt,
            schema: r#"{"enum":["Safe","Spam","Hate","NeedsHuman"]}"#,
            prompt_digest: "d", parameters: &[("temperature", "0"), ("epoch", epoch)],
        },
    )
    .unwrap()
}

const P1: &str = "Classify the post for moderation.";
const P2: &str = "Classify the post for moderation. Be strict about spam.";

type Err = Box<dyn std::error::Error>;
type Table = BTreeMap<String, String>; // key "question/attestor" -> JSON row

fn verdict<Q: Question, A: Serialize + for<'de> Deserialize<'de>>(
    what: &str,
    t: &Table,
    q: &Q,
    r: &attest::Reader<Q, A>,
) -> Result<String, Err> {
    let key = match QuestionId::from_question(q) {
        Ok(id) => format!("{}/{}", id, r.id()),
        Err(e) => {
            // a question with no id has no row to read: refused before any lookup
            let out = format!("REFUSED, no id: {e}");
            println!("  {what:<55} {out}");
            return Ok(out);
        }
    };
    let out = match t.get(&key) {
        None => "MISS (ask)".to_string(),
        Some(j) => {
            let s: Stored<A> = serde_json::from_str(j)?;
            match s.into_current(r, q) {
                Ok(_) => "CURRENT".to_string(),
                Err(Rejection::AttestorChanged(_)) => "STALE: AttestorChanged".to_string(),
                Err(Rejection::BasisChanged { lost, gained, .. }) => {
                    format!("STALE: BasisChanged lost=[{}] gained=[{}]", lost, gained)
                }
                Err(Rejection::DifferentQuestion(_)) => "STALE: DifferentQuestion".to_string(),
                #[allow(unreachable_patterns)]
                Err(e) => format!("STALE other: {e}"),
            }
        }
    };
    println!("  {what:<55} {out}");
    Ok(out)
}

fn put<Q: Question, A: Serialize>(t: &mut Table, a: &Attestation<Q, A>) -> Result<(), Err> {
    t.insert(format!("{}/{}", a.question(), a.attestor()), serde_json::to_string(a)?);
    Ok(())
}

fn main() -> Result<(), Err> {
    let m1 = model(P1, "1");
    let scan_fn = Function::new(CRATE, "domain-scan", "1", scan)?;
    let decide_fn = Function::new(CRATE, "decide", "1", decide)?;
    let final_fn = Function::new(CRATE, "finalize", "1", finalize)?;
    let moderator: Attestor<AppealQ, Ruling> = Attestor::human(CRATE, "mod:lee", "guidelines-2026-09")?;

    let bl = |v: &str, items: &[&str]| Versioned::new("blocklist", v, Blocklist { domains: items.iter().map(|s| s.to_string()).collect() });
    let post = || Post { text: "buy cheap pills at pills.example now".into(), tags: ["b", "a"].iter().map(|s| s.to_string()).collect() };
    let post_reordered = || Post { text: "buy cheap pills at pills.example now".into(), tags: ["a", "b", "a"].iter().map(|s| s.to_string()).collect() };

    let mut table = Table::new();
    // --- round 1
    let label = m1.record(&post(), Answer::Given(Label::Safe))?;
    put(&mut table, &label)?;
    let dq = DomainScan { text: post().text, blocklist: bl("2026-09", &["bad.example"])? };
    let domains = scan_fn.ask(&dq)?;
    put(&mut table, &domains)?;
    let decision_q = |l: &Attestation<Post, Label>, d: &Attestation<DomainScan, BTreeSet<String>>, pol: &'static str| -> Result<DecisionQ, Err> {
        Ok(DecisionQ { post: post(), label: l.clone(), domains: d.clone(), policy: Versioned::new("policy", "v3", pol)? })
    };
    let dec_q = decision_q(&label, &domains, "remove spam")?;
    let decision = decide_fn.ask(&dec_q)?;
    println!("decision = {:?}", decision.given());
    put(&mut table, &decision)?;

    // Appeal on the decision: user says it was wrongly removed (here it was Allow; use the appeal anyway)
    let appeal_q = |d: &Attestation<DecisionQ, Action>| AppealQ {
        of_input: *d.question(),
        of_attestor: *d.attestor(),
        of_answer: *d.answer_digest(),
        decision: d.clone(),
    };
    let appeal = moderator.record(&appeal_q(&decision), Answer::Given(Ruling::Upheld))?;
    put(&mut table, &appeal)?;
    let final_q = |d: &Attestation<DecisionQ, Action>, a: Option<&Attestation<AppealQ, Ruling>>| FinalQ {
        post: post(),
        decision: d.clone(),
        appeal: a.cloned(),
    };
    let fin = final_fn.ask(&final_q(&decision, Some(&appeal)))?;
    put(&mut table, &fin)?;
    println!("final = {:?}", fin.given());

    println!("\n[baseline: everything current?]");
    verdict("label", &table, &post(), &m1)?;
    verdict("domains", &table, &dq, &scan_fn)?;
    verdict("decision", &table, &dec_q, &decide_fn)?;
    verdict("appeal", &table, &appeal_q(&decision), &moderator)?;
    verdict("final", &table, &final_q(&decision, Some(&appeal)), &final_fn)?;

    println!("\n[change that should NOT matter: tag order/repeats]");
    verdict("label with reordered+repeated tags", &table, &post_reordered(), &m1)?;

    println!("\n[prompt bumped (P2) but model says same word]: label under m2");
    let m2 = model(P2, "1");
    verdict("label under m2 (new attestor)", &table, &post(), &m2)?;
    let label2 = m2.record(&post(), Answer::Given(Label::Safe))?;
    put(&mut table, &label2)?;
    // decision question built from new label: same words, same role -> is decision current?
    let dec_q2 = decision_q(&label2, &domains, "remove spam")?;
    verdict("decision rebuilt on label2 (same words, new prompt)", &table, &dec_q2, &decide_fn)?;

    println!("\n[model re-draw says Spam]");
    let label3 = m2.record(&post(), Answer::Given(Label::Spam))?;
    let dec_q3 = decision_q(&label3, &domains, "remove spam")?;
    verdict("decision rebuilt on label3 (Spam)", &table, &dec_q3, &decide_fn)?;
    let decision3 = decide_fn.ask(&dec_q3)?;
    println!("  new decision = {:?}", decision3.given());
    verdict("appeal against OLD decision, with new decision as target", &table, &appeal_q(&decision3), &moderator)?;
    verdict("final built on decision3 + old appeal", &table, &final_q(&decision3, Some(&appeal)), &final_fn)?;

    println!("\n[blocklist grows with unrelated domain, label bumped 2026-10]");
    let dq2 = DomainScan { text: post().text, blocklist: bl("2026-10", &["bad.example", "worse.example"])? };
    verdict("domains scan", &table, &dq2, &scan_fn)?;
    let domains2 = scan_fn.ask(&dq2)?;
    println!("  same answer digest? {}", domains2.answer_digest() == domains.answer_digest());
    let dec_q4 = decision_q(&label, &domains2, "remove spam")?;
    verdict("decision (domains re-asked, same hits)", &table, &dec_q4, &decide_fn)?;

    println!("\n[blocklist now matches pills.example]");
    let dq3 = DomainScan { text: post().text, blocklist: bl("2026-11", &["pills.example"])? };
    let domains3 = scan_fn.ask(&dq3)?;
    let dec_q5 = decision_q(&label, &domains3, "remove spam")?;
    verdict("decision (domains hit)", &table, &dec_q5, &decide_fn)?;

    println!("\n[policy text edited without moving label]");
    let dec_q6 = decision_q(&label, &domains, "remove spam and hate")?;
    verdict("decision (policy text edited, label same)", &table, &dec_q6, &decide_fn)?;

    println!("\n[moderator guidelines bumped]");
    let moderator2: Attestor<AppealQ, Ruling> = Attestor::human(CRATE, "mod:lee", "guidelines-2026-10")?;
    verdict("appeal under moderator2", &table, &appeal_q(&decision), &moderator2)?;
    println!("  (does the final, which rests on the appeal, notice? it's built from the old appeal attestation)");
    verdict("final", &table, &final_q(&decision, Some(&appeal)), &final_fn)?;
    let appeal_b = moderator2.record(&appeal_q(&decision), Answer::Given(Ruling::Upheld))?;
    verdict("final rebuilt on appeal by moderator2 (same words)", &table, &final_q(&decision, Some(&appeal_b)), &final_fn)?;
    let appeal_c = moderator2.record(&appeal_q(&decision), Answer::Given(Ruling::Overturned))?;
    verdict("final rebuilt on appeal Overturned", &table, &final_q(&decision, Some(&appeal_c)), &final_fn)?;
    verdict("final with NO appeal (appeal withdrawn)", &table, &final_q(&decision, None), &final_fn)?;

    println!("\n[model temperature changed]");
    let m3: Attestor<Post, Label> = Attestor::model(CRATE, ModelConfig { name: "mod-classifier", model: "stub-model-2026-09-01", prompt: P1, schema: r#"{"enum":["Safe","Spam","Hate","NeedsHuman"]}"#, prompt_digest: "d", parameters: &[("temperature", "0.7"), ("epoch", "1")] })?;
    verdict("label under temp 0.7", &table, &post(), &m3)?;

    println!("\n[declined answers, outages, edits]");
    let nl1 = m1.record(&post(), Answer::Declined { detail: "refused: policy".into() })?;
    let nl2 = m1.record(&post(), Answer::Declined { detail: "refused: different words".into() })?;
    println!("  Declined digests equal across different detail text? {}", nl1.answer_digest() == nl2.answer_digest());
    println!("  Declined digest == Given(Safe) digest? {}", nl1.answer_digest() == label.answer_digest());
    let dec_ng = decision_q(&nl1, &domains, "remove spam")?;
    let decision_ng = decide_fn.ask(&dec_ng)?;
    println!("  decision on Declined label = {:?} / {:?}", decision_ng.given(), decision_ng.answer());
    // An outage is the caller's own error and never reaches `record`: nothing is stored, and the library has no type for it.
    let outage = Err::<(), _>(std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"));
    println!("  outage recorded nothing? {}", outage.is_err());
    let edited = Post { text: "buy cheap pills at pills.example now!".into(), tags: ["a", "b"].iter().map(|s| s.to_string()).collect() };
    println!("  edited post same QuestionId? {}", QuestionId::from_question(&edited)? == QuestionId::from_question(&post())?);
    let nfc = Post { text: "caf\u{e9}".into(), tags: BTreeSet::new() };
    let nfd = Post { text: "cafe\u{301}".into(), tags: BTreeSet::new() };
    println!("  NFC vs NFD same QuestionId? {} (documented: normalise yourself)", QuestionId::from_question(&nfc)? == QuestionId::from_question(&nfd)?);
    let empty_tag = Post { text: "x".into(), tags: BTreeSet::new() };
    let none_tag = Post { text: "x".into(), tags: [String::new()].into_iter().collect() };
    println!("  tags [] vs [\"\"] same QuestionId? {}", QuestionId::from_question(&empty_tag)? == QuestionId::from_question(&none_tag)?);

    println!("\n[two moderators, appeals held as a set]");
    #[derive(Question)]
    #[question(kind = "modq.panel.v1", output = bool)]
    struct PanelQ {
        post: Post,
        // the appeals are all about one appeal question (of this decision answer), named by its own fields and held as a set
        of_input: QuestionId,
        of_attestor: AttestorId,
        of_answer: AnswerDigest,
        #[question(upstream, about = vec![AppealQ::named(self.of_input, self.of_attestor, self.of_answer)])]
        appeals: AnswerSet<Attestation<AppealQ, Ruling>>,
    }
    let panel_fn = Function::new(CRATE, "panel", "1", |q: &PanelQ| {
        let over = q.appeals.iter().filter(|a| a.given() == Some(&Ruling::Overturned)).count();
        Answer::Given(over * 2 > q.appeals.len())
    })?;
    let kim: Attestor<AppealQ, Ruling> = Attestor::human(CRATE, "mod:kim", "guidelines-2026-09")?;
    let ak = kim.record(&appeal_q(&decision), Answer::Given(Ruling::Overturned))?;
    let panel_a = PanelQ { post: post(), of_input: *decision.question(), of_attestor: *decision.attestor(), of_answer: *decision.answer_digest(), appeals: [appeal.clone(), ak.clone()].into_iter().collect() };
    let panel_b = PanelQ { post: post(), of_input: *decision.question(), of_attestor: *decision.attestor(), of_answer: *decision.answer_digest(), appeals: [ak.clone(), appeal.clone()].into_iter().collect() };
    let pa = panel_fn.ask(&panel_a)?;
    put(&mut table, &pa)?;
    verdict("panel in other order", &table, &panel_b, &panel_fn)?;
    let panel_c = PanelQ { post: post(), of_input: *decision.question(), of_attestor: *decision.attestor(), of_answer: *decision.answer_digest(), appeals: [ak.clone()].into_iter().collect() };
    verdict("panel with one fewer appeal (same QuestionId?)", &table, &panel_c, &panel_fn)?;
    println!("  panel_a/panel_c same QuestionId? {}", QuestionId::from_question(&panel_a)? == QuestionId::from_question(&panel_c)?);

    println!("\n[function body changed, version NOT bumped (documented hole)]");
    let decide_sneaky = Function::new(CRATE, "decide", "1", |_: &DecisionQ| Answer::Given(Action::Escalate))?;
    verdict("decision under a different body, same name+version", &table, &dec_q, &decide_sneaky)?;

    println!("\n[json round trip + registry row]");
    println!("{}", serde_json::to_string_pretty(&m1.identity())?);
    println!("{}", table.values().next().unwrap());
    // tampering
    let k = format!("{}/{}", QuestionId::from_question(&post())?, m1.id());
    let tampered = table[&k].replace("\"Safe\"", "\"Spam\"");
    let r: Result<Stored<Label>, _> = serde_json::from_str(&tampered);
    match r {
        Ok(s) => println!("tampered parsed; into_current -> {:?}", s.into_current(&m1, &post()).map(|_| "ok").map_err(|_| "rejected")),
        Err(e) => println!("tampered row refused at read: {e}"),
    }
    Ok(())
}
