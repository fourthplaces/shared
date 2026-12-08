//! Fraud scoring: cheap rule check -> model -> analyst. Final decision is a composite / a function.
use attest::{crate_name, Answer, Attestation, Attestor, Encode, Function, Question, QuestionId, ModelConfig, CrateName, Rejection, Stored, Versioned};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const CRATE: CrateName = crate_name!();

#[derive(Encode, Clone, Debug)]
enum Channel { Card { last4: u16 }, Wire { iban: String }, Wallet }

#[derive(Question, Clone)]
#[question(kind = "g1.fraud.txn.v1", output = ())]
struct Txn {
    cents: u64,
    country: String,
    merchant: String,
    channel: Channel,
    flags: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuleVerdict { Clear, Suspicious, Block }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Band { Low, Medium, High }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Disposition { Fraud, Legit, NeedInfo }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome { Approve, Decline, Hold }

// Stage 1: the rule table is outside state, with the day for velocity windows.
#[derive(Question, Clone)]
#[question(kind = "g1.fraud.rules.v1", output = RuleVerdict)]
struct RuleCheck {
    txn: Txn,
    #[question(state)]
    blocklist: Versioned<Vec<String>>,
    #[question(state)]
    day: Versioned<()>,
}
// Stage 2: score the txn only; no dependency on rules in the *question* the model sees...
// but we want it to run only when rules said Suspicious, so it rests on the rules answer.
#[derive(Question, Clone)]
#[question(kind = "g1.fraud.score.v1", output = Band)]
struct Score { txn: Txn, #[question(upstream, about = RuleCheck::named(self.txn.clone()))] rules: Attestation<RuleCheck, RuleVerdict> }
// Stage 3: the analyst sees txn + rules + (maybe) model.
#[derive(Question, Clone)]
#[question(kind = "g1.fraud.case.v1", output = Disposition)]
struct Case {
    txn: Txn,
    #[question(upstream, about = RuleCheck::named(self.txn.clone()))] rules: Attestation<RuleCheck, RuleVerdict>,
    #[question(upstream, about = Score { txn: self.txn.clone(), rules: self.rules.clone() })] model: Option<Attestation<Score, Band>>,
}
// Final decision as a plain function over whatever ran.
#[derive(Question, Clone)]
#[question(kind = "g1.fraud.decision.v1", output = Outcome)]
struct Decision {
    txn: Txn,
    #[question(upstream, about = RuleCheck::named(self.txn.clone()))] rules: Attestation<RuleCheck, RuleVerdict>,
    #[question(upstream, about = Score { txn: self.txn.clone(), rules: self.rules.clone() })] model: Option<Attestation<Score, Band>>,
    #[question(upstream, about = Case { txn: self.txn.clone(), rules: self.rules.clone(), model: self.model.clone() })] analyst: Option<Attestation<Case, Disposition>>,
}

fn rules(version: &'static str) -> Function<RuleCheck, RuleVerdict> {
    Function::new(CRATE, "rules", version, |r: &RuleCheck| {
        if r.blocklist.value().iter().any(|m| *m == r.txn.merchant) { return Answer::Given(RuleVerdict::Block); }
        if r.txn.cents > 500_000 || r.txn.country != "US" { Answer::Given(RuleVerdict::Suspicious) } else { Answer::Given(RuleVerdict::Clear) }
    }).unwrap()
}
fn scorer(epoch: &'static str) -> Attestor<Score, Band> {
    Attestor::model(CRATE, ModelConfig { name: "risk-scorer", model: "risk-lm-2026-03-15", prompt: "Rate the fraud risk of this transaction.", schema: r#"{"enum":["low","medium","high"]}"#, prompt_digest: "d", parameters: &[("temperature","0"),("epoch",epoch)] }).unwrap()
}
fn analyst(guidelines: &'static str) -> Attestor<Case, Disposition> { Attestor::human(CRATE, "analyst:eve", guidelines).unwrap() }
fn decide(version: &'static str) -> Function<Decision, Outcome> {
    Function::new(CRATE, "decide", version, |d: &Decision| {
        if let Some(Disposition::Fraud) = d.analyst.as_ref().and_then(|a| a.given()) { return Answer::Given(Outcome::Decline); }
        if let Some(Disposition::Legit) = d.analyst.as_ref().and_then(|a| a.given()) { return Answer::Given(Outcome::Approve); }
        match d.rules.given() {
            Some(RuleVerdict::Block) => Answer::Given(Outcome::Decline),
            Some(RuleVerdict::Clear) => Answer::Given(Outcome::Approve),
            _ => match d.model.as_ref().and_then(|m| m.given()) { Some(Band::Low) => Answer::Given(Outcome::Approve), _ => Answer::Given(Outcome::Hold) },
        }
    }).unwrap()
}

fn show<Q: Question, A: Serialize + serde::de::DeserializeOwned>(tag: &str, row: &str, r: &attest::Reader<Q, A>, q: &Q) {
    let s: Stored<A> = serde_json::from_str(row).unwrap();
    println!("  {tag}: {}", match s.into_current(r, q) { Ok(_) => "CURRENT".into(), Err(Rejection::AttestorChanged(_)) => "AttestorChanged".into(), Err(Rejection::BasisChanged{..}) => "BasisChanged".into(), Err(e) => format!("other: {e}") });
}
fn bl(v: &[&str]) -> Versioned<Vec<String>> { Versioned::new("blocklist", "r1", v.iter().map(|s| s.to_string()).collect()).unwrap() }
fn day(d: &'static str) -> Versioned<()> { Versioned::new("day", d, ()).unwrap() }

struct Run { rq: RuleCheck, rv: Attestation<RuleCheck, RuleVerdict> }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let r1 = rules("1");
    let scorer1 = scorer("1");
    let eve = analyst("playbook-7");
    let d1 = decide("1");

    let mk_txn = |cents: u64, country: &str, merchant: &str| Txn { cents, country: country.into(), merchant: merchant.into(), channel: Channel::Card { last4: 4242 }, flags: ["first-time".to_string(), "night".to_string()].into_iter().collect() };
    // three txns: obviously fine, suspicious, blocklisted
    let t_ok = mk_txn(1_200, "US", "grocer");
    let t_sus = mk_txn(900_000, "BR", "electronics");
    let t_bad = mk_txn(5_000, "US", "scam-r-us");

    let run = |t: &Txn, blk: &[&str], d: &'static str| -> Result<Run, Box<dyn std::error::Error>> {
        let rq = RuleCheck { txn: t.clone(), blocklist: bl(blk), day: day(d) };
        let rv = r1.ask(&rq)?;
        Ok(Run { rq, rv })
    };
    let a = run(&t_ok, &["scam-r-us"], "2026-10-03")?;
    let b = run(&t_sus, &["scam-r-us"], "2026-10-03")?;
    let c = run(&t_bad, &["scam-r-us"], "2026-10-03")?;
    println!("rules: ok={:?} sus={:?} bad={:?}", a.rv.given(), b.rv.given(), c.rv.given());

    // model only for the suspicious one
    let sq = Score { txn: t_sus.clone(), rules: b.rv.clone() };
    let band = scorer1.record(&sq, Answer::Given(Band::High))?;
    // analyst reviews
    let cq = Case { txn: t_sus.clone(), rules: b.rv.clone(), model: Some(band.clone()) };
    let disp = eve.record(&cq, Answer::Given(Disposition::Fraud))?;
    // decisions
    let dq_ok = Decision { txn: t_ok.clone(), rules: a.rv.clone(), model: None, analyst: None };
    let dq_sus = Decision { txn: t_sus.clone(), rules: b.rv.clone(), model: Some(band.clone()), analyst: Some(disp.clone()) };
    let dq_bad = Decision { txn: t_bad.clone(), rules: c.rv.clone(), model: None, analyst: None };
    let (o_ok, o_sus, o_bad) = (d1.ask(&dq_ok)?, d1.ask(&dq_sus)?, d1.ask(&dq_bad)?);
    println!("decisions: ok={:?} sus={:?} bad={:?}", o_ok.given(), o_sus.given(), o_bad.given());
    let rows = (serde_json::to_string(&o_ok)?, serde_json::to_string(&o_sus)?, serde_json::to_string(&o_bad)?);
    let row_band = serde_json::to_string(&band)?;
    let row_disp = serde_json::to_string(&disp)?;

    println!("1. model prompt bump (epoch 2), model redraws the same band for t_sus:");
    let scorer2 = scorer("2");
    let band2 = scorer2.record(&sq, Answer::Given(Band::High))?;
    show("model row itself", &row_band, &scorer2, &sq);
    let cq2 = Case { model: Some(band2.clone()), ..cq.clone() };
    show("analyst row", &row_disp, &eve, &cq2);
    show("decision t_sus", &rows.1, &d1, &Decision { model: Some(band2.clone()), analyst: Some(disp.clone()), ..dq_sus.clone() });
    show("decision t_ok (model never ran) via function", &rows.0, &d1, &dq_ok);

    println!("2. model changes its mind (Low) -> analyst stale, decision stale:");
    let band3 = scorer2.record(&sq, Answer::Given(Band::Low))?;
    show("analyst row", &row_disp, &eve, &Case { model: Some(band3.clone()), ..cq.clone() });

    println!("3. blocklist edit adds 'electronics' but label NOT moved (r1):");
    let rq_edit = RuleCheck { blocklist: bl(&["scam-r-us", "electronics"]), ..b.rq.clone() };
    show("rules t_sus", &serde_json::to_string(&b.rv)?, &r1, &rq_edit);
    let rq_edit2 = RuleCheck { blocklist: bl(&["scam-r-us", "grocer"]), ..a.rq.clone() };
    show("rules t_ok when an unrelated merchant is added... (grocer!)", &serde_json::to_string(&a.rv)?, &r1, &rq_edit2);
    let rq_unrel = RuleCheck { blocklist: bl(&["scam-r-us", "zzz-other"]), ..a.rq.clone() };
    show("rules t_ok when an irrelevant merchant is added (answer would be the same)", &serde_json::to_string(&a.rv)?, &r1, &rq_unrel);

    println!("4. day rolls over (velocity window state):");
    let rq_day = RuleCheck { day: day("2026-10-04"), ..a.rq.clone() };
    show("rules t_ok next day", &serde_json::to_string(&a.rv)?, &r1, &rq_day);

    println!("5. rules function bump '1'->'2' with identical behaviour:");
    let r2 = rules("2");
    show("rules t_ok under v2", &serde_json::to_string(&a.rv)?, &r2, &a.rq);
    let a2 = r2.ask(&a.rq)?;
    show("decision t_ok after rules v2 same verdict", &rows.0, &d1, &Decision { rules: a2.clone(), ..dq_ok.clone() });
    // t_ok decision ids
    println!("   rules attestation role equal across v1/v2 -> early cutoff holds: {}", a.rv.answer_digest() == a2.answer_digest());

    println!("6. analyst playbook bump: ");
    let eve2 = analyst("playbook-8");
    show("analyst row under playbook-8", &row_disp, &eve2, &cq);
    println!("   decision t_sus under new analyst role (analyst answer absent now):");
    show("decision t_sus with analyst None", &rows.1, &d1, &Decision { analyst: None, ..dq_sus.clone() });

    println!("7. person agrees with model: analyst said Fraud while model said High; now model attestation replaced by human-only path");
    // ... a question with the analyst as sole source, rests on nothing
    #[derive(Question)] #[question(kind = "g1.fraud.manual.v1", output = Disposition)] struct Manual { txn: Txn }
    let manual: Attestor<Manual, Disposition> = Attestor::human(CRATE, "analyst:eve", "playbook-7")?;
    let m = manual.record(&Manual { txn: t_sus.clone() }, Answer::Given(Disposition::Legit))?;
    show("manual row after model prompt bump", &serde_json::to_string(&m)?, &manual, &Manual { txn: t_sus.clone() });

    println!("8. the cascade is the `decide` function over the Decision question (no composite constructor): a model bump does not touch a txn the model never ran for");
    show("decision row for t_ok (rules-only), nothing moved", &rows.0, &d1, &dq_ok);
    let _model_bumped = scorer("2");
    show("decision row for t_ok after MODEL prompt bump (model never ran for it)", &rows.0, &d1, &dq_ok);

    println!("9. attestor hygiene: swapped args to human()");
    let swapped: Attestor<Case, Disposition> = Attestor::human(CRATE, "playbook-7", "analyst:eve")?;
    println!("   swapped analyst id == real analyst id? {}", swapped.id() == eve.id());
    println!("   identity json: {}", serde_json::to_string(&eve.identity())?);

    println!("10. two models drawn: draws differ, digest differ; which one the analyst saw");
    let draw_a = scorer1.record(&sq, Answer::Given(Band::High))?;
    let draw_b = scorer1.record(&sq, Answer::Given(Band::Medium))?;
    println!("   same question {} same attestor {} digests differ {}", draw_a.question()==draw_b.question(), draw_a.attestor()==draw_b.attestor(), draw_a.answer_digest()!=draw_b.answer_digest());
    show("analyst (saw High) checked against Medium draw", &row_disp, &eve, &Case { model: Some(draw_b), ..cq.clone() });

    println!("11. same txn id after reordering flags? {}", QuestionId::from_question(&t_ok)? == QuestionId::from_question(&Txn { flags: ["night".to_string(), "first-time".to_string(), "night".to_string()].into_iter().collect(), ..t_ok.clone() })?);
    println!("    channel Card{{4242}} vs Wallet differ? {}", QuestionId::from_question(&t_ok)? != QuestionId::from_question(&Txn { channel: Channel::Wallet, ..t_ok.clone() })?);
    println!("12. miswired whole-Attestation: decision for t_ok resting on the model's answer about t_sus");
    let miswired = Decision { txn: t_ok.clone(), rules: a.rv.clone(), model: Some(band.clone()), analyst: None };
    match d1.ask(&miswired) {
        Ok(wrong) => println!("   ask ACCEPTED it: {:?}; Decision question id same as correct one: {}", wrong.given(), QuestionId::from_question(&miswired)? == QuestionId::from_question(&dq_ok)?),
        Err(e) => println!("   ask REFUSED: {e}"),
    }
    match QuestionId::from_question(&miswired) { Ok(id) => println!("   QuestionId::from_question: {id}"), Err(e) => println!("   QuestionId::from_question REFUSED, so there is no row key to look up: {e}") }
    Ok(())
}
