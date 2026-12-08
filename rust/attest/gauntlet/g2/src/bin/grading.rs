//! LLM output grading with a human gold set.
use attest::{
    origin, Answer, Attestation, Attestor, Function, Input, InputId, Model, NoReply, Origin, Reader, Rejection, Stored,
    Upstream,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const ORIGIN: Origin = origin!();

#[derive(Input, Clone)]
#[input(kind = "grade.item.v1")]
struct Item {
    prompt: String,
    output: String,
}

const JUDGE_PROMPT: &str = "Score the output 1-5 for helpfulness. Reply with one digit.";
const JUDGE_SCHEMA: &str = r#"{"type":"integer","minimum":1,"maximum":5}"#;

fn judge(prompt: &'static str, model: &'static str, temp: &'static str) -> Attestor<Item, u64> {
    Attestor::model(ORIGIN, Model {
        name: "judge",
        model,
        prompt,
        schema: JUDGE_SCHEMA,
        params: &[("temperature", temp)],
    })
    .unwrap()
}

// --- agreement between judge and gold on one item
#[derive(Input)]
#[input(kind = "grade.agree.v1")]
struct AgreeQ {
    item: Item,
    #[input(upstream)]
    judge: Attestation<Item, u64>,
    #[input(upstream)]
    gold: Attestation<GoldQ, u64>,
}

// Gold: the lead annotator rules on an item, resting on both annotators' labels (adjudication is an answer).
#[derive(Input)]
#[input(kind = "grade.gold.v1")]
struct GoldQ {
    item: Item,
    #[input(upstream)]
    a: Upstream<Item, u64>,
    #[input(upstream)]
    b: Upstream<Item, u64>,
}

fn agree(q: &AgreeQ) -> Answer<i64> {
    match (q.judge.given(), q.gold.given()) {
        (Some(j), Some(g)) => Answer::Given(*j as i64 - *g as i64),
        _ => Answer::NotGiven { detail: "missing score".into() },
    }
}

#[derive(Input)]
#[input(kind = "grade.report.v1")]
struct ReportQ {
    gold_set: String,
    tolerance: u64,
    #[input(upstream, set)]
    agreements: Vec<Attestation<AgreeQ, i64>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Report {
    n: u64,
    within_tolerance: u64,
    mean_abs_delta: f64,
    bias: f64,
}

fn report(q: &ReportQ) -> Answer<Report> {
    let ds: Vec<i64> = q.agreements.iter().filter_map(|a| a.given().copied()).collect();
    let n = ds.len() as u64;
    Answer::Given(Report {
        n,
        within_tolerance: ds.iter().filter(|d| d.unsigned_abs() <= q.tolerance).count() as u64,
        mean_abs_delta: ds.iter().map(|d| d.abs() as f64).sum::<f64>() / n as f64, // NaN when n == 0
        bias: ds.iter().sum::<i64>() as f64 / n as f64,
    })
}

type Err = Box<dyn std::error::Error>;
type Rows = BTreeMap<String, String>;

fn check<I: Input, A: Serialize + for<'de> Deserialize<'de>>(label: &str, rows: &Rows, q: &I, r: &Reader<I, A>) -> bool {
    let key = format!("{}/{}", InputId::of(q), r.id());
    let (ok, res) = match rows.get(&key) {
        None => (false, "MISS".to_string()),
        Some(j) => match serde_json::from_str::<Stored<A>>(j) {
            Err(e) => (false, format!("UNREADABLE: {e}")),
            Ok(s) => match s.into_current(r, q) {
                Ok(_) => (true, "CURRENT".into()),
                Err(Rejection::BasisChanged { lost, gained, .. }) => (false, format!("BasisChanged lost=[{lost}] gained=[{gained}]")),
                Err(e) => (false, format!("{e}")),
            },
        },
    };
    println!("  {label:<56} {res}");
    ok
}
fn put<I: Input, A: Serialize>(rows: &mut Rows, a: &Attestation<I, A>) {
    rows.insert(format!("{}/{}", a.input(), a.attestor()), serde_json::to_string(a).unwrap());
}

fn main() -> Result<(), Err> {
    let items: Vec<Item> = (1..=4).map(|i| Item { prompt: format!("question {i}"), output: format!("answer {i}") }).collect();
    let j1 = judge(JUDGE_PROMPT, "stub-judge-2026-06-01", "0");
    let ann_a: Attestor<Item, u64> = Attestor::human(ORIGIN, "annotator:ana", "rubric-v1")?;
    let ann_b: Attestor<Item, u64> = Attestor::human(ORIGIN, "annotator:bo", "rubric-v1")?;
    let lead: Attestor<GoldQ, u64> = Attestor::human(ORIGIN, "lead:cam", "rubric-v1")?;
    let agree_fn = Function::new(ORIGIN, "agree", "1", agree)?;
    let report_fn = Function::new(ORIGIN, "grader-report", "1", report)?;
    let mut rows = Rows::new();

    let judge_scores = [5u64, 3, 4, 2];
    let ana = [5u64, 3, 3, 2];
    let bo = [5u64, 4, 3, 1];
    let lead_scores = [5u64, 4, 3, 2];

    let mut judged = vec![];
    let mut golds = vec![];
    for (i, it) in items.iter().enumerate() {
        let jd = j1.record(it, Answer::Given(judge_scores[i]))?;
        let a = ann_a.record(it, Answer::Given(ana[i]))?;
        let b = ann_b.record(it, Answer::Given(bo[i]))?;
        let gq = GoldQ { item: it.clone(), a: a.same_question(it)?, b: b.same_question(it)? };
        let g = lead.record(&gq, Answer::Given(lead_scores[i]))?;
        for x in [&jd, &a, &b] { put(&mut rows, x); }
        put(&mut rows, &g);
        judged.push(jd);
        golds.push((a, b, g));
    }
    let agreements = |j: &[Attestation<Item, u64>], g: &[(Attestation<Item, u64>, Attestation<Item, u64>, Attestation<GoldQ, u64>)]| -> Result<Vec<Attestation<AgreeQ, i64>>, Err> {
        let mut out = vec![];
        for (i, it) in items.iter().enumerate().take(j.len()) {
            out.push(agree_fn.ask(&AgreeQ { item: it.clone(), judge: j[i].clone(), gold: g[i].2.clone() })?);
        }
        Ok(out)
    };
    let ag = agreements(&judged, &golds)?;
    for a in &ag { put(&mut rows, a); }
    let rq = |ag: Vec<Attestation<AgreeQ, i64>>, tol: u64| ReportQ { gold_set: "gold-2026-10".into(), tolerance: tol, agreements: ag };
    let r1 = report_fn.ask(&rq(ag.clone(), 1))?;
    put(&mut rows, &r1);
    println!("report = {:?}", r1.given());

    println!("\n[baseline]");
    check("report", &rows, &rq(ag.clone(), 1), &report_fn);

    println!("\n[judge prompt bumped, identical scores]");
    let j2 = judge("Score the output 1-5 for helpfulness. Reply with ONE digit only.", "stub-judge-2026-06-01", "0");
    let mut judged2 = vec![];
    for (i, it) in items.iter().enumerate() {
        check(&format!("judge item {i} under new prompt"), &rows, it, &j2);
        judged2.push(j2.record(it, Answer::Given(judge_scores[i]))?);
    }
    let ag2 = agreements(&judged2, &golds)?;
    check("agree[0] on new judge draw", &rows, &AgreeQ { item: items[0].clone(), judge: judged2[0].clone(), gold: golds[0].2.clone() }, &agree_fn);
    check("report on new judge draw (same scores)", &rows, &rq(ag2.clone(), 1), &report_fn);

    println!("\n[new judge model: one score differs on item 2 (4 -> 3)]");
    let mut judged3 = judged2.clone();
    judged3[2] = j2.record(&items[2], Answer::Given(3))?;
    let ag3 = agreements(&judged3, &golds)?;
    check("agree[2] with judge=3", &rows, &AgreeQ { item: items[2].clone(), judge: judged3[2].clone(), gold: golds[2].2.clone() }, &agree_fn);
    check("report with item 2 moved", &rows, &rq(ag3.clone(), 1), &report_fn);
    let r3 = report_fn.ask(&rq(ag3.clone(), 1))?;
    println!("  new report = {:?}", r3.given());

    println!("\n[tolerance 1 -> 0 is a different question]");
    check("report tolerance 0", &rows, &rq(ag.clone(), 0), &report_fn);
    println!("  same InputId? {}", InputId::of(&rq(ag.clone(), 0)) == InputId::of(&rq(ag.clone(), 1)));

    println!("\n[gold set grows by one item]");
    let it5 = Item { prompt: "question 5".into(), output: "answer 5".into() };
    let j5 = j1.record(&it5, Answer::Given(4))?;
    let a5 = ann_a.record(&it5, Answer::Given(4))?;
    let b5 = ann_b.record(&it5, Answer::Given(4))?;
    let g5 = lead.record(&GoldQ { item: it5.clone(), a: a5.same_question(&it5)?, b: b5.same_question(&it5)? }, Answer::Given(4))?;
    let ag5 = agree_fn.ask(&AgreeQ { item: it5.clone(), judge: j5, gold: g5 })?;
    let mut bigger = ag.clone();
    bigger.push(ag5);
    check("report with 5th item", &rows, &rq(bigger.clone(), 1), &report_fn);

    println!("\n[set semantics vs a function that counts]");
    let mut dup = ag.clone();
    dup.push(ag[0].clone());
    let q_dup = rq(dup, 1);
    println!("  n in a stored report = {:?}", r1.given().map(|r| r.n));
    println!("  duplicated item, same InputId? {}", InputId::of(&q_dup) == InputId::of(&rq(ag.clone(), 1)));
    check("report over [a0,a1,a2,a3,a0]", &rows, &q_dup, &report_fn);
    println!("  ...but asking it directly says n = {:?}", report_fn.ask(&q_dup)?.given().map(|r| r.n));

    println!("\n[#[input(set)] on a plain Vec read order/count-sensitively by a function]");
    #[derive(Input)]
    #[input(kind = "grade.tags.v1")]
    struct Tags {
        #[input(set)]
        tags: Vec<String>,
    }
    let first_and_count = Function::new(ORIGIN, "first-and-count", "1", |t: &Tags| Answer::Given((t.tags.first().cloned().unwrap_or_default(), t.tags.len() as u64)))?;
    let t_ab = Tags { tags: vec!["a".into(), "b".into()] };
    let t_baa = Tags { tags: vec!["b".into(), "a".into(), "a".into()] };
    let stored_tags = first_and_count.ask(&t_ab)?;
    put(&mut rows, &stored_tags);
    println!("  stored answer for [a,b] = {:?}", stored_tags.given());
    check("[b,a,a] (function would say (b,3))", &rows, &t_baa, &first_and_count);
    println!("  fresh ask for [b,a,a] = {:?}", first_and_count.ask(&t_baa)?.given());

    println!("\n[order of items in set]");
    let mut rev = ag.clone();
    rev.reverse();
    check("report with agreements reversed", &rows, &rq(rev, 1), &report_fn);

    println!("\n[annotator A's guidelines bumped to rubric-v2]");
    let ann_a2: Attestor<Item, u64> = Attestor::human(ORIGIN, "annotator:ana", "rubric-v2")?;
    for (i, it) in items.iter().enumerate() {
        check(&format!("ana label {i} under rubric-v2"), &rows, it, &ann_a2);
        if i == 1 { break; }
    }
    // relabel item 2 only: 3 -> 4
    let a2n = ann_a2.record(&items[2], Answer::Given(4))?;
    let gq = GoldQ { item: items[2].clone(), a: a2n.same_question(&items[2])?, b: golds[2].1.same_question(&items[2])? };
    check("lead's gold on item 2 after ana relabel (same words? no: 3->4)", &rows, &gq, &lead);
    let a2s = ann_a2.record(&items[1], Answer::Given(3))?;
    let gq1 = GoldQ { item: items[1].clone(), a: a2s.same_question(&items[1])?, b: golds[1].1.same_question(&items[1])? };
    check("lead's gold on item 1 after ana relabel (same words 3)", &rows, &gq1, &lead);

    println!("\n[a model draw twice, different answers]");
    let d1 = j1.record(&items[0], Answer::Given(5))?;
    let d2 = j1.record(&items[0], Answer::Given(4))?;
    println!("  same input/attestor ids: {}/{}, digests differ: {}", d1.input() == d2.input(), d1.attestor() == d2.attestor(), d1.answer_digest() != d2.answer_digest());
    let q_d1 = AgreeQ { item: items[0].clone(), judge: d1.clone(), gold: golds[0].2.clone() };
    let q_d2 = AgreeQ { item: items[0].clone(), judge: d2.clone(), gold: golds[0].2.clone() };
    println!("  stored agree[0] vs draw 1: ");
    check("agree[0] against judge draw 1 (stored was draw 5)", &rows, &q_d1, &agree_fn);
    check("agree[0] against judge draw 2 (=4)", &rows, &q_d2, &agree_fn);

    println!("\n[NaN answer: an empty gold set]");
    match report_fn.ask(&rq(vec![], 1)) {
        Ok(a) => println!("  served: {:?}", a.given()),
        Err(e) => println!("  refused: permanent={} : {e}", e.is_permanent()),
    }
    let wrapped: Result<(), NoReply> = report_fn.ask(&rq(vec![], 1)).map(|_| ()).map_err(|e| NoReply::new(e));
    println!("  wrapped permanent? {}", wrapped.unwrap_err().is_permanent());

    println!("\n[float round trip]");
    let wr = report_fn.ask(&rq(ag3.clone(), 1))?;
    let js = serde_json::to_string(&wr)?;
    let back: Stored<Report> = serde_json::from_str(&js)?;
    println!("  stored report row = {}", js.split("\"answer\":").nth(1).unwrap());
    println!("  float report round-trips and is current: {}", back.into_current(&report_fn, &rq(ag3.clone(), 1)).is_ok());

    println!("\n[temperature change / epoch]");
    let j_hot = judge(JUDGE_PROMPT, "stub-judge-2026-06-01", "0.7");
    check("judge item 0 at temp 0.7", &rows, &items[0], &j_hot);

    println!("\n[wrong-reader cross-check: ana's row read through bo]");
    check("ana's label read via bo", &rows, &items[0], &ann_b);
    // read ana's row through bo's reader by hand
    let key = format!("{}/{}", InputId::of(&items[0]), ann_a.id());
    let st: Stored<u64> = serde_json::from_str(&rows[&key])?;
    println!("  {:?}", st.into_current(&ann_b, &items[0]).map(|_| "current").map_err(|e| e.to_string()));

    println!("\n[ensemble composite of two judges]");
    let jb = Attestor::<Item, u64>::model(ORIGIN, Model { name: "judge-b", model: "other-family-2026-05", prompt: JUDGE_PROMPT, schema: JUDGE_SCHEMA, params: &[] })?;
    #[derive(Input)]
    #[input(kind = "grade.ensemble.v1")]
    struct EnsQ {
        item: Item,
        #[input(upstream)]
        a: Upstream<Item, u64>,
        #[input(upstream)]
        b: Upstream<Item, u64>,
    }
    let ens = |jbm: &Attestor<Item, u64>| Attestor::<EnsQ, u64>::composite(ORIGIN, "judge-ensemble", "mean-round-up-v1", &[*j1.id(), *jbm.id()]);
    let ens1 = ens(&jb)?;
    let ra = j1.record(&items[0], Answer::Given(5))?;
    let rb = jb.record(&items[0], Answer::Given(4))?;
    let eq = EnsQ { item: items[0].clone(), a: ra.same_question(&items[0])?, b: rb.same_question(&items[0])? };
    let e1 = ens1.record(&eq, Answer::Given(5))?;
    put(&mut rows, &e1);
    check("ensemble baseline", &rows, &eq, &ens1);
    let jb2 = Attestor::<Item, u64>::model(ORIGIN, Model { name: "judge-b", model: "other-family-2026-05", prompt: "Score 1-5. One digit.", schema: JUDGE_SCHEMA, params: &[] })?;
    let ens2 = ens(&jb2)?;
    let rb2 = jb2.record(&items[0], Answer::Given(4))?;
    let eq2 = EnsQ { item: items[0].clone(), a: ra.same_question(&items[0])?, b: rb2.same_question(&items[0])? };
    check("ensemble after judge-b prompt bump, same words", &rows, &eq2, &ens2);

    println!("\n[tampered score]");
    let k = format!("{}/{}", InputId::of(&items[0]), ann_a.id());
    let t = rows[&k].replace("\"given\":5", "\"given\":1");
    match serde_json::from_str::<Stored<u64>>(&t) { Ok(_) => println!("  tamper accepted at parse"), Err(e) => println!("  refused: {e}") }
    Ok(())
}
