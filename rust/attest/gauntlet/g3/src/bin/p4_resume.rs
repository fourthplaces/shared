// Resume screening: model extracts skills, a function checks must-haves, a model screens, recruiters override.
#[path = "../db.rs"]
mod db;
use attest::{origin, Answer, Attestation, Attestor, Encode, Function, Input, Model, Origin, Rejection, Versioned};
use db::{Db, Lookup};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

const ORIGIN: Origin = origin!();

#[derive(Input)] #[input(kind = "hiring.resume.v1")] struct Resume { doc_hash: String }
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone)] struct Skills(BTreeSet<String>);
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)] struct Fit { met: u32, total: u32 }
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)] enum Verdict { Advance, Maybe, Reject }
#[derive(Encode, Serialize, Deserialize, Clone)] struct Reqs { must: Vec<String> }

#[derive(Input)] #[input(kind = "hiring.match.v1")]
struct MatchQ { resume: Resume, job: String, #[input(upstream)] skills: Attestation<Resume, Skills>, #[input(state)] reqs: Versioned<Reqs> }

#[derive(Input)] #[input(kind = "hiring.screen.v1")]
struct ScreenQ { resume: Resume, job: String, #[input(upstream)] skills: Attestation<Resume, Skills>, #[input(upstream)] fit: Attestation<MatchQ, Fit> }

// a recruiter reads the resume and the posting; they do not read the model's skills, so nothing of the model rests under them
#[derive(Input)] #[input(kind = "hiring.recruiter-read.v1")]
struct HumanQ { resume: Resume, job: String, #[input(state)] posting: Versioned<String> }

#[derive(Input)] #[input(kind = "hiring.outcome.v1")]
struct OutcomeQ {
    resume: Resume,
    job: String,
    override_needs_reconfirm: bool,
    #[input(upstream)] model: Attestation<ScreenQ, Verdict>,
    #[input(upstream)] recruiter: Option<Attestation<HumanQ, Verdict>>,
}

#[derive(Input)] #[input(kind = "hiring.queue.v1")]
struct QueueQ { resume: Resume, job: String, #[input(upstream)] outcome: Attestation<OutcomeQ, Verdict> }

const SKILLS_PROMPT: &str = "List the technical skills stated in the resume.";
const SCREEN_PROMPT: &str = "Given the skills and the must-have fit, advance, maybe or reject.";
fn skills_model(epoch: &'static str) -> Attestor<Resume, Skills> {
    Attestor::model(ORIGIN, Model { name: "skills", model: "xtract-2026-03-01", prompt: SKILLS_PROMPT, schema: r#"{"type":"array"}"#, params: &[("epoch", epoch)] }).unwrap()
}
fn screen_model(epoch: &'static str) -> Attestor<ScreenQ, Verdict> {
    Attestor::model(ORIGIN, Model { name: "screen", model: "judge-2026-04-01", prompt: SCREEN_PROMPT, schema: r#"{"enum":["advance","maybe","reject"]}"#, params: &[("temperature", "0"), ("epoch", epoch)] }).unwrap()
}

struct World { texts: HashMap<String, String>, skill_calls: u32, screen_calls: u32, flip_borderline: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let matcher = Function::new(ORIGIN, "match-must-haves", "1", |q: &MatchQ| match q.skills.given() {
        Some(s) => { let r = q.reqs.value(); Answer::Given(Fit { met: r.must.iter().filter(|m| s.0.contains(*m)).count() as u32, total: r.must.len() as u32 }) }
        None => Answer::NotGiven { detail: "no skills".into() } })?;
    let adjudicate = Function::new(ORIGIN, "recruiter-beats-model", "1", |q: &OutcomeQ| {
        if q.override_needs_reconfirm { return Answer::NotGiven { detail: "recruiter override needs reconfirmation".into() }; }
        match q.recruiter.as_ref().and_then(|r| r.given()).or(q.model.given()) { Some(v) => Answer::Given(*v), None => Answer::NotGiven { detail: "undecided".into() } } })?;
    let queue = Function::new(ORIGIN, "queue-priority", "1", |q: &QueueQ| Answer::Given(match q.outcome.given() { Some(Verdict::Advance) => 2u8, Some(Verdict::Maybe) => 1, _ => 0 }))?;

    let world = RefCell::new(World { texts: HashMap::new(), skill_calls: 0, screen_calls: 0, flip_borderline: false });
    for (h, t) in [("r1", "rust postgres kubernetes"), ("r2", "rust python"), ("r3", "java spring"), ("r4", "rust postgres"), ("r5", "scanned-image-no-text"), ("r6", "rust kubernetes postgres python")] {
        world.borrow_mut().texts.insert(h.into(), t.into());
    }
    let job = "backend-1";
    let mut db = Db::default();
    let reqs = |l: &'static str, must: &[&str]| Versioned::new("reqs", l, Reqs { must: must.iter().map(|s| s.to_string()).collect() }).unwrap();
    let posting = |t: &str| Versioned::new("posting", "text", t.to_string()).unwrap();

    // run the pipeline for all resumes; recruiters: map doc -> human attestation (read back through the role index when we need it)
    let run = |label: &str, sk: &Attestor<Resume, Skills>, sc: &Attestor<ScreenQ, Verdict>, rq: Versioned<Reqs>, post: Versioned<String>, rec: &Attestor<HumanQ, Verdict>, db: &mut Db| -> Result<Vec<(String, Option<Verdict>, u8)>, Box<dyn std::error::Error>> {
        let (s0, c0) = (world.borrow().skill_calls, world.borrow().screen_calls);
        let (mut fits, mut outs, mut queues) = (0, 0, 0);
        let mut result = vec![];
        for h in ["r1", "r2", "r3", "r4", "r5", "r6"] {
            let r = || Resume { doc_hash: h.into() };
            let skills = match db.get(sk, &r()) { Lookup::Current(a) => a, _ => {
                world.borrow_mut().skill_calls += 1;
                let text = world.borrow().texts[h].clone();
                let ans = if text.starts_with("scanned") { Answer::NotGiven { detail: "no extractable text".into() } } else { Answer::Given(Skills(text.split(' ').map(String::from).collect())) };
                let a = sk.record(&r(), ans)?; db.put(&a); a } };
            let mq = MatchQ { resume: r(), job: job.into(), skills: skills.clone(), reqs: rq.clone() };
            let fit = match db.get(&matcher, &mq) { Lookup::Current(a) => a, _ => { fits += 1; let a = matcher.ask(&mq)?; db.put(&a); a } };
            let sq = ScreenQ { resume: r(), job: job.into(), skills, fit: fit.clone() };
            let model = match db.get(sc, &sq) { Lookup::Current(a) => a, _ => {
                world.borrow_mut().screen_calls += 1;
                let f = fit.given();
                let ans = match f { None => Answer::NotGiven { detail: "no fit".into() }, Some(f) => {
                    let mut v = if f.met == f.total { Verdict::Advance } else if f.met * 2 >= f.total { Verdict::Maybe } else { Verdict::Reject };
                    if world.borrow().flip_borderline && v == Verdict::Maybe { v = Verdict::Reject }
                    Answer::Given(v) } };
                let a = sc.record(&sq, ans)?; db.put(&a); a } };
            // recruiter row: current, absent, or present-but-stale (do NOT silently fall back to the model)
            let hq = HumanQ { resume: r(), job: job.into(), posting: post.clone() };
            let (recruiter, stale) = match db.get_by_role(rec, &hq) {
                Lookup::Current(a) => (Some(a), false),
                Lookup::Stale(Rejection::AttestorChanged(_)) | Lookup::Stale(Rejection::BasisChanged { .. }) => (None, true),
                _ => (None, false) };
            let oq = OutcomeQ { resume: r(), job: job.into(), override_needs_reconfirm: stale, model, recruiter };
            let out = match db.get(&adjudicate, &oq) { Lookup::Current(a) => a, _ => { outs += 1; let a = adjudicate.ask(&oq)?; db.put(&a); a } };
            let qq = QueueQ { resume: r(), job: job.into(), outcome: out.clone() };
            let pr = match db.get(&queue, &qq) { Lookup::Current(a) => a, _ => { queues += 1; let a = queue.ask(&qq)?; db.put(&a); a } };
            result.push((h.to_string(), out.given().copied(), *pr.given().unwrap()));
        }
        let w = world.borrow();
        println!("{label}: skill calls {}, screen calls {}, fits {fits}, outcomes {outs}, queue {queues}", w.skill_calls - s0, w.screen_calls - c0);
        Ok(result)
    };

    let rec7: Attestor<HumanQ, Verdict> = Attestor::human(ORIGIN, "recruiter:7", "hiring-guide-2026q3")?;
    let (sk1, sc1) = (skills_model("1"), screen_model("1"));
    let base_reqs = || reqs("r1", &["rust", "postgres"]);
    let show = |v: &[(String, Option<Verdict>, u8)]| println!("   {}", v.iter().map(|(h, o, p)| format!("{h}:{}/{p}", o.map(|v| format!("{v:?}")).unwrap_or("-".into()))).collect::<Vec<_>>().join(" "));

    let r = run("first", &sk1, &sc1, base_reqs(), posting("Backend engineer. Rust and Postgres."), &rec7, &mut db)?; show(&r);
    run("again", &sk1, &sc1, base_reqs(), posting("Backend engineer. Rust and Postgres."), &rec7, &mut db)?;
    let sc2 = screen_model("2");
    run("screen epoch bump, same words", &sk1, &sc2, base_reqs(), posting("Backend engineer. Rust and Postgres."), &rec7, &mut db)?;
    world.borrow_mut().flip_borderline = true;
    let sc3 = screen_model("3");
    let r = run("screen epoch 3 flips Maybe->Reject", &sk1, &sc3, base_reqs(), posting("Backend engineer. Rust and Postgres."), &rec7, &mut db)?; show(&r);

    // recruiter overrides r2 (model says Reject) -> Advance; r4 agrees with model
    for (h, v) in [("r2", Verdict::Advance), ("r4", Verdict::Advance)] {
        let hq = HumanQ { resume: Resume { doc_hash: h.into() }, job: job.into(), posting: posting("Backend engineer. Rust and Postgres.") };
        let a = rec7.record(&hq, Answer::Given(v))?; db.put_r(&rec7, &a);
    }
    let r = run("recruiter overrides r2, agrees on r4", &sk1, &sc3, base_reqs(), posting("Backend engineer. Rust and Postgres."), &rec7, &mut db)?; show(&r);
    // guidelines bumped BEFORE anything else changes: the two overrides must read as "needs reconfirmation", not as "no override"
    let rec7b: Attestor<HumanQ, Verdict> = Attestor::human(ORIGIN, "recruiter:7", "hiring-guide-2026q4")?;
    let p0 = "Backend engineer. Rust and Postgres.";
    let r = run("recruiter guidelines bumped", &sk1, &sc3, base_reqs(), posting(p0), &rec7b, &mut db)?; show(&r);
    for (h, v) in [("r2", Verdict::Advance), ("r4", Verdict::Advance)] {
        let hq = HumanQ { resume: Resume { doc_hash: h.into() }, job: job.into(), posting: posting(p0) };
        let a = rec7b.record(&hq, Answer::Given(v))?; db.put_r(&rec7b, &a);
    }
    let r = run("recruiter reconfirmed under new guidelines", &sk1, &sc3, base_reqs(), posting(p0), &rec7b, &mut db)?; show(&r);
    let r = run("posting typo fixed (whitespace only)", &sk1, &sc3, base_reqs(), posting("Backend engineer.  Rust and Postgres."), &rec7b, &mut db)?; show(&r);
    let r = run("must-haves gain kubernetes", &sk1, &sc3, reqs("r2", &["rust", "postgres", "kubernetes"]), posting(p0), &rec7b, &mut db)?; show(&r);
    let sk2 = skills_model("2");
    run("skills model re-drawn (same words)", &sk2, &sc3, reqs("r2", &["rust", "postgres", "kubernetes"]), posting(p0), &rec7b, &mut db)?;

    // resume edited (typo fix): new doc_hash, so a new question: the override does not travel
    let edited = Resume { doc_hash: "r2-edited".into() };
    let hq = HumanQ { resume: edited, job: job.into(), posting: posting(p0) };
    println!("override on edited resume: {}", match db.get_by_role(&rec7b, &hq) { Lookup::Miss => "none (asks the recruiter again)", _ => "found" });

    // two recruiters disagree on r6
    #[derive(Input)] #[input(kind = "hiring.outcome-panel.v1")]
    struct PanelQ { resume: Resume, job: String, #[input(upstream)] model: Attestation<ScreenQ, Verdict>, #[input(upstream, set)] humans: Vec<Attestation<HumanQ, Verdict>> }
    let panel = Function::new(ORIGIN, "any-reject-wins", "1", |q: &PanelQ| {
        let vs: Vec<Verdict> = q.humans.iter().filter_map(|h| h.given().copied()).collect();
        if vs.is_empty() { return q.model.given().copied().map(Answer::Given).unwrap_or(Answer::NotGiven { detail: "undecided".into() }); }
        Answer::Given(if vs.contains(&Verdict::Reject) { Verdict::Reject } else if vs.iter().all(|v| *v == Verdict::Advance) { Verdict::Advance } else { Verdict::Maybe })
    })?;
    let rec9: Attestor<HumanQ, Verdict> = Attestor::human(ORIGIN, "recruiter:9", "hiring-guide-2026q4")?;
    let r6 = || Resume { doc_hash: "r6".into() };
    let hq6 = || HumanQ { resume: r6(), job: job.into(), posting: posting(p0) };
    let (a7, a9) = (rec7b.record(&hq6(), Answer::Given(Verdict::Reject))?, rec9.record(&hq6(), Answer::Given(Verdict::Advance))?);
    let Lookup::Current(sk) = db.get(&sk1, &r6()) else { unreachable!() };
    let fit = match db.get(&matcher, &MatchQ { resume: r6(), job: job.into(), skills: sk.clone(), reqs: reqs("r2", &["rust", "postgres", "kubernetes"]) }) { Lookup::Current(a) => a, _ => unreachable!() };
    let sq = ScreenQ { resume: r6(), job: job.into(), skills: sk, fit };
    let Lookup::Current(m6) = db.get(&sc3, &sq) else { unreachable!() };
    let q1 = PanelQ { resume: r6(), job: job.into(), model: m6.clone(), humans: vec![a7.clone(), a9.clone()] };
    let q2 = PanelQ { resume: r6(), job: job.into(), model: m6.clone(), humans: vec![a9.clone(), a7.clone()] };
    println!("panel answer {:?}; same id with humans reordered: {}", panel.ask(&q1)?.given(), attest::InputId::of(&q1) == attest::InputId::of(&q2));
    let stored = serde_json::to_string(&panel.ask(&q1)?)?;
    let st: attest::Stored<Verdict> = serde_json::from_str(&stored)?;
    println!("reordered panel reads current: {}", st.into_current(&panel, &q2).is_ok());
    // recruiter 9 is dropped from the panel: the basis lost one entry
    let st: attest::Stored<Verdict> = serde_json::from_str(&stored)?;
    let q3 = PanelQ { resume: r6(), job: job.into(), model: m6, humans: vec![a7] };
    println!("panel with one recruiter dropped: {}", match st.into_current(&panel, &q3) { Ok(_) => "CURRENT".to_string(), Err(e) => format!("{e}") });
    println!("rows {}", db.0.len());
    Ok(())
}
