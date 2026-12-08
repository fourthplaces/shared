use attest::{crate_name, Answer, Attestation, Attestor, Encode, Function, Question, QuestionId, ModelConfig, CrateName};
use g8::Db;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const CRATE: CrateName = crate_name!();

#[derive(Encode, Clone, Debug, PartialEq)]
enum Form { Article, Listing }
#[derive(Encode, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Page { url: String, html: String }

#[derive(Question, Clone)] #[question(kind = "g8.stencil-learn.v1", output = Stencil)]
struct LearnQ { site: String, form: Form, samples: BTreeSet<Page> }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
struct Stencil { fields: BTreeMap<String, String> } // field -> line marker
#[derive(Question)] #[question(kind = "g8.stencil-apply.v1", output = Fields)]
struct ApplyQ { learned_from: LearnQ, page: Page, #[question(upstream, about = self.learned_from)] stencil: Attestation<LearnQ, Stencil> }
type Fields = BTreeMap<String, String>;
#[derive(Question, Clone)] #[question(kind = "g8.stencil-gold.v1", output = Fields)]
struct GoldQ { page: Page }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
enum CaseResult { Match, Mismatch { wrong: Vec<String> } }
#[derive(Question)] #[question(kind = "g8.stencil-case.v1", output = CaseResult)]
struct CaseQ {
    site: String, form: Form, learned_from: LearnQ, page: Page,
    #[question(upstream, about = ApplyQ::named(self.learned_from.clone(), self.page.clone()))] applied: Attestation<ApplyQ, Fields>,
    #[question(upstream, about = GoldQ { page: self.page.clone() })] gold: Attestation<GoldQ, Fields>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
struct Proof { matched: u64, total: u64, ok: bool }
#[derive(Question)] #[question(kind = "g8.stencil-prove.v1", output = Proof)]
struct ProveQ {
    site: String, form: Form, min_permille: u64, learned_from: LearnQ,
    // [evidence] the unseen pages the proof is over: a bag, so the question names them (as a set, as `set` said)
    pages: BTreeSet<Page>,
    #[question(upstream, about = self.pages.iter().map(|p| CaseQ::named(self.site.clone(), self.form.clone(), self.learned_from.clone(), p.clone())).collect::<Vec<_>>())]
    cases: attest::AnswerSet<Attestation<CaseQ, CaseResult>>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
enum Decision { Ship, Hold }
#[derive(Question, Clone)] #[question(kind = "g8.stencil-override.v1", output = Decision)]
struct OverrideQ { site: String, form: Form }
#[derive(Question)] #[question(kind = "g8.stencil-ship.v1", output = Decision)]
struct ShipQ {
    site: String, form: Form, min_permille: u64, learned_from: LearnQ, pages: BTreeSet<Page>,
    #[question(upstream, about = ProveQ::named(self.site.clone(), self.form.clone(), self.min_permille, self.learned_from.clone(), self.pages.clone()))] proof: Attestation<ProveQ, Proof>,
    #[question(upstream, about = OverrideQ { site: self.site.clone(), form: self.form.clone() })] person: Option<Attestation<OverrideQ, Decision>>,
}

const LEARN_V1: &str = "Given sample pages of one site and form, name the line marker for each field.";
const LEARN_V2: &str = "Given sample pages of one site and form, name the line marker for each field. Prefer stable markers.";

struct Rig {
    learner: Attestor<LearnQ, Stencil>,
    apply: Function<ApplyQ, Fields>,
    case: Function<CaseQ, CaseResult>,
    prove: Function<ProveQ, Proof>,
    ship: Function<ShipQ, Decision>,
    gold: Attestor<GoldQ, Fields>,
    ovr: Attestor<OverrideQ, Decision>,
}
impl Rig {
    fn new(prompt: &'static str, guide: &str, apply_v: &str) -> Rig {
        Rig {
            learner: Attestor::model(CRATE, ModelConfig { name: "stencil-learner", model: "learn-model-2026-06-01", prompt, schema: r#"{"fields":{"<name>":"<marker>"}}"#, prompt_digest: "d", parameters: &[("temperature", "0")] }).unwrap(),
            apply: Function::new(CRATE, "apply-stencil", apply_v, |q: &ApplyQ| match q.stencil.given() {
                None => Answer::Declined { detail: "no stencil".into() },
                Some(st) => Answer::Given(st.fields.iter().filter_map(|(f, m)| q.page.html.lines().find_map(|l| l.strip_prefix(m.as_str())).map(|v| (f.clone(), v.trim().to_string()))).collect()),
            }).unwrap(),
            case: Function::new(CRATE, "judge-case", "1", |q: &CaseQ| match (q.applied.given(), q.gold.given()) {
                (Some(a), Some(g)) => {
                    let wrong: Vec<String> = g.iter().filter(|(k, v)| a.get(*k) != Some(*v)).map(|(k, _)| k.clone()).collect();
                    Answer::Given(if wrong.is_empty() { CaseResult::Match } else { CaseResult::Mismatch { wrong } })
                }
                _ => Answer::Declined { detail: "missing applied or gold".into() },
            }).unwrap(),
            prove: Function::new(CRATE, "prove-stencil", "1", |q: &ProveQ| {
                let total = q.cases.len() as u64;
                if total == 0 { return Answer::Declined { detail: "no unseen pages".into() }; }
                let matched = q.cases.iter().filter(|c| c.given() == Some(&CaseResult::Match)).count() as u64;
                Answer::Given(Proof { matched, total, ok: matched * 1000 >= q.min_permille * total })
            }).unwrap(),
            ship: Function::new(CRATE, "ship-rule", "1", |q: &ShipQ| match (q.person.as_ref().and_then(|p| p.given()), q.proof.given()) {
                (Some(d), _) => Answer::Given(d.clone()),
                (None, Some(p)) => Answer::Given(if p.ok { Decision::Ship } else { Decision::Hold }),
                (None, None) => Answer::Declined { detail: "no proof".into() },
            }).unwrap(),
            gold: Attestor::human(CRATE, "ana", guide).unwrap(),
            ovr: Attestor::human(CRATE, "ana", guide).unwrap(),
        }
    }
}

// the world: a site template renders pages; the stub learner reads "marker value" lines.
fn page(site: &str, i: u32, sponsored: bool, redesign: bool) -> Page {
    let (t, b, d) = if redesign { ("H1>", "AUTHOR>", "WHEN>") } else if site == "news.example" { ("title:", "by:", "date:") } else { ("TITLE=", "WHO=", "DATE=") };
    let by = if sponsored { String::new() } else { format!("{b} Reporter {i}\n") };
    Page { url: format!("https://{site}/p/{i}"), html: format!("{t} Story {i}\n{by}{d} 2026-09-{:02}\nbody blah", i + 1) }
}
fn stub_learn(sample: &Page) -> Stencil {
    let mut f = BTreeMap::new();
    for (name, i) in [("title", 0), ("byline", 1), ("date", 2)] {
        if let Some(l) = sample.html.lines().nth(i) { if let Some(pos) = l.find(|c: char| c == ':' || c == '=' || c == '>') { f.insert(name.to_string(), l[..=pos].to_string()); } }
    }
    Stencil { fields: f }
}
fn gold_for(p: &Page, i: u32, sponsored: bool) -> Fields {
    let mut m = Fields::new();
    m.insert("title".into(), format!("Story {i}"));
    m.insert("byline".into(), if sponsored { "Staff".into() } else { format!("Reporter {i}") });
    m.insert("date".into(), format!("2026-09-{:02}", i + 1));
    let _ = p; m
}

struct Job { site: &'static str, form: Form, redesign: bool, pages_redesign: bool, extra_sample: bool, unseen: Vec<u32>, sponsored: Vec<u32> }

fn run(rig: &Rig, db: &mut Db, job: &Job, tag: &str) -> Option<Decision> {
    let seen = |db_: &mut Db| { let _ = db_; };
    seen(db);
    let mut samples: Vec<Page> = (0..3).map(|i| page(job.site, i, false, job.redesign)).collect();
    if job.extra_sample { samples.push(page(job.site, 9, false, job.redesign)); }
    let lq = LearnQ { site: job.site.into(), form: job.form.clone(), samples: samples.iter().cloned().collect() };
    let st = db.ensure(&rig.learner, &lq, "learn", || rig.learner.record(&lq, Answer::Given(stub_learn(&samples[0]))));
    let mut cases = vec![];
    let mut pages = BTreeSet::new();
    for &i in &job.unseen {
        let sp = job.sponsored.contains(&i);
        let pg = page(job.site, i, sp, job.redesign || job.pages_redesign);
        // (the hand-written guard that stood here, `assert!(st.question() == &QuestionId::from_question(&lq))`, is the question's own `about` now)
        let aq = ApplyQ { learned_from: lq.clone(), page: pg.clone(), stencil: st.clone() };
        let applied = db.ensure(&rig.apply, &aq, "apply", || rig.apply.ask(&aq));
        let gq = GoldQ { page: pg.clone() };
        let g = db.ensure(&rig.gold, &gq, "gold", || rig.gold.record(&gq, Answer::Given(gold_for(&pg, i, sp))));
        let cq = CaseQ { site: job.site.into(), form: job.form.clone(), learned_from: lq.clone(), page: pg.clone(), applied, gold: g };
        pages.insert(pg.clone());
        cases.push(db.ensure(&rig.case, &cq, "case", || rig.case.ask(&cq)));
    }
    let pq = ProveQ { site: job.site.into(), form: job.form.clone(), min_permille: 800, learned_from: lq.clone(), pages: pages.clone(), cases: cases.into_iter().collect() };
    let proof = db.ensure(&rig.prove, &pq, "prove", || rig.prove.ask(&pq));
    let oq = OverrideQ { site: job.site.into(), form: job.form.clone() };
    let person = db.current(&rig.ovr, &oq, "override").unwrap();
    let sq = ShipQ { site: job.site.into(), form: job.form.clone(), min_permille: 800, learned_from: lq.clone(), pages: pages.clone(), proof: proof.clone(), person };
    let d = db.ensure(&rig.ship, &sq, "ship", || rig.ship.ask(&sq));
    println!("{tag}: {} {:?}: proof={:?} decision={:?}", job.site, job.form, proof.given(), d.given());
    d.given().cloned()
}

fn delta(db: &Db, before: &BTreeMap<String, u64>) -> String {
    db.calls.iter().filter(|(k, v)| before.get(*k) != Some(*v)).map(|(k, v)| format!("{k}+{}", v - before.get(k).copied().unwrap_or(0))).collect::<Vec<_>>().join(" ")
}

fn main() {
    let out = format!("{}/p3.json", std::env::var("CARGO_TARGET_DIR").unwrap());
    let jobs = |redesign: bool, extra: bool| vec![
        Job { site: "news.example", form: Form::Article, redesign, pages_redesign: false, extra_sample: extra, unseen: vec![3, 4, 5, 6, 7], sponsored: vec![] },
        Job { site: "city.example", form: Form::Article, redesign: false, pages_redesign: false, extra_sample: false, unseen: vec![3, 4, 5, 6, 7], sponsored: vec![5] }, // 1 of 5 lacks byline: 80%
        Job { site: "news.example", form: Form::Listing, redesign: false, pages_redesign: false, extra_sample: false, unseen: vec![3, 4], sponsored: vec![3, 4] },
    ];
    let mut db = Db::default();
    let r1 = Rig::new(LEARN_V1, "guide-1", "1");
    println!("== round 1 =="); let b = db.calls.clone();
    for j in jobs(false, false) { run(&r1, &mut db, &j, "r1"); }
    println!("calls: {}", delta(&db, &b));

    db.save(&out);
    let mut db = Db::load(&out);
    println!("== reload, nothing changed =="); let b = db.calls.clone();
    for j in jobs(false, false) { run(&r1, &mut db, &j, "r1b"); }
    println!("calls: [{}]", delta(&db, &b));

    println!("== person overrides the Hold on the Listing stencil =="); 
    let oq = OverrideQ { site: "news.example".into(), form: Form::Listing };
    let ov = r1.ovr.record(&oq, Answer::Given(Decision::Ship)).unwrap();
    db.put(&ov, &r1.ovr); let b = db.calls.clone();
    for j in jobs(false, false) { run(&r1, &mut db, &j, "r1c"); }
    println!("calls: {}", delta(&db, &b));

    println!("== learner prompt v2, same stencils =="); let b = db.calls.clone();
    let r2 = Rig::new(LEARN_V2, "guide-1", "1");
    for j in jobs(false, false) { run(&r2, &mut db, &j, "r2"); }
    println!("calls: {}", delta(&db, &b));

    println!("== apply function v2 (same behaviour) =="); let b = db.calls.clone();
    let r3 = Rig::new(LEARN_V2, "guide-1", "2");
    for j in jobs(false, false) { run(&r3, &mut db, &j, "r3"); }
    println!("calls: {}", delta(&db, &b));

    println!("== one more sample page for news/Article (same stencil learned) =="); let b = db.calls.clone();
    for j in jobs(false, true) { run(&r3, &mut db, &j, "r4"); }
    println!("calls: {}", delta(&db, &b));

    println!("== gold relabelled under guide-2 (same fields) =="); let b = db.calls.clone();
    let r5 = Rig::new(LEARN_V2, "guide-2", "2");
    for j in jobs(false, true) { run(&r5, &mut db, &j, "r5"); }
    println!("calls: {}", delta(&db, &b));

    println!("== news.example redesigned: old stencil on new pages vs relearned =="); let b = db.calls.clone();
    for j in jobs(true, true) { run(&r5, &mut db, &j, "r6"); }
    println!("calls: {}", delta(&db, &b));

    println!("== drift: OLD stencil (learned before redesign) applied to redesigned pages =="); let b = db.calls.clone();
    let mut old_job = jobs(false, true).remove(0);
    old_job.pages_redesign = true;
    run(&r5, &mut db, &old_job, "drift");
    println!("calls: {}", delta(&db, &b));

    println!("== probes ==");
    // set semantics of samples
    let (a, c) = (page("news.example", 0, false, false), page("news.example", 1, false, false));
    let q1 = LearnQ { site: "s".into(), form: Form::Article, samples: [a.clone(), c.clone()].into() };
    let q2 = LearnQ { site: "s".into(), form: Form::Article, samples: [c.clone(), a.clone(), a.clone()].into_iter().collect() };
    println!("samples order/repeats ignored: {}", QuestionId::from_question(&q1).unwrap() == QuestionId::from_question(&q2).unwrap());
    let q3 = LearnQ { site: "s".into(), form: Form::Listing, samples: [a.clone(), c.clone()].into() };
    println!("form is part of the question: {}", QuestionId::from_question(&q1).unwrap() != QuestionId::from_question(&q3).unwrap());
    // the wrong-stencil trap: a stencil learned for city.example applied to a news.example page, WITHOUT my hand-written guard
    let lq_city = LearnQ { site: "city.example".into(), form: Form::Article, samples: (0..3).map(|i| page("city.example", i, false, false)).collect() };
    let lq_news = LearnQ { site: "news.example".into(), form: Form::Article, samples: (0..3).map(|i| page("news.example", i, false, false)).collect() };
    let city_st = r5.learner.record(&lq_city, Answer::Given(stub_learn(lq_city.samples.iter().next().unwrap()))).unwrap();
    let bad = ApplyQ { learned_from: lq_news.clone(), page: page("news.example", 3, false, false), stencil: city_st.clone() };
    match r5.apply.ask(&bad) {
        Ok(bad_att) => {
            println!("wrong-site stencil accepted by types; attestation says applied from news question, rests on city stencil: stored as a normal row (answer {:?})", bad_att.given());
            println!("  basis: {}", bad_att.basis());
        }
        Err(e) => println!("wrong-site stencil REFUSED: {e}"),
    }
    // size
    let big = Page { url: "u".into(), html: "x".repeat(2 * 1024 * 1024) };
    let t = std::time::Instant::now();
    let _ = QuestionId::from_question(&GoldQ { page: big }).unwrap();
    println!("QuestionId::from_question on a 2 MiB page: {:?}", t.elapsed());
    // the cost of embedding the learn question (20 pages of 200 KB) in every apply question
    let heavy = LearnQ { site: "big".into(), form: Form::Article, samples: (0..20).map(|i| Page { url: format!("u{i}"), html: "y".repeat(200_000) }).collect() };
    let st = Attestor::<LearnQ, Stencil>::model(CRATE, ModelConfig { name: "stencil-learner", model: "m-2026", prompt: LEARN_V1, schema: "s", prompt_digest: "d", parameters: &[] }).unwrap().record(&heavy, Answer::Given(Stencil { fields: BTreeMap::new() })).unwrap();
    let t = std::time::Instant::now();
    for _ in 0..10 { let _ = QuestionId::from_question(&ApplyQ { learned_from: heavy.clone(), page: page("big", 1, false, false), stencil: st.clone() }).unwrap(); }
    println!("QuestionId::from_question(ApplyQ embedding a 4 MB LearnQ) x10 (incl clone): {:?}", t.elapsed());
}
