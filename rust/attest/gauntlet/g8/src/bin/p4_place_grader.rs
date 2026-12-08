use attest::{origin, Answer, Attestation, Attestor, Function, Input, InputId, Model, NoReply, Origin, Versioned};
use g8::Db;
use serde::{Deserialize, Serialize};

const ORIGIN: Origin = origin!();

// ============ PLACE RESOLUTION THROUGH A VENDOR ============
#[derive(Input)] #[input(kind = "g8.place-norm.v1")]
struct NormQ { raw: String }
#[derive(Input)] #[input(kind = "g8.place-alias.v1")]
struct AliasQ { raw: String, #[input(upstream)] norm: Attestation<NormQ, String>, #[input(state)] aliases: Versioned<Vec<(String, String)>> }
#[derive(Input)] #[input(kind = "g8.place-vendor.v1")]
struct VendorQ { raw: String, #[input(upstream)] norm: Attestation<NormQ, String>, #[input(state)] gazetteer: Versioned<()> }
#[derive(Input)] #[input(kind = "g8.place-fix.v1")]
struct FixQ { raw: String }
#[derive(Input)] #[input(kind = "g8.place-final.v1")]
struct FinalPlaceQ {
    raw: String,
    #[input(upstream)] alias: Attestation<AliasQ, AliasHit>,
    #[input(upstream)] vendor: Option<Attestation<VendorQ, Place>>,
    #[input(upstream)] person: Option<Attestation<FixQ, Place>>,
}
#[derive(Input)] #[input(kind = "g8.region-tag.v1")]
struct RegionQ { story: String, #[input(upstream)] place: Attestation<FinalPlaceQ, String> }

#[derive(Serialize, Deserialize, PartialEq, Clone, Debug)]
struct Place { id: String, name: String, lat: f64, lon: f64 }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
enum AliasHit { Hit(String), Miss }

const TAG_PROMPT: &str = "Name the region bucket for this place id.";

fn vendor_stub(norm: &str, rev: u32) -> Option<Place> {
    let wobble = rev as f64 * 0.0001; // coordinates drift between API versions; ids do not
    match norm {
        "saint paul mn" | "st paul mn" => Some(Place { id: "gn:5045360".into(), name: "Saint Paul".into(), lat: 44.944 + wobble, lon: -93.093 }),
        "atitlan" => Some(Place { id: "gn:3598".into(), name: "Atitlan".into(), lat: 14.69 + wobble, lon: -91.2 }),
        _ => None,
    }
}

// ============ EDITION GRADER WITH A HUMAN GOLD SET ============
#[derive(Input)] #[input(kind = "g8.edition-grade.v1")]
struct EditionQ { edition: String, start_day: u64, end_day: u64, text_hash: String }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
struct Grade { score: u64 }
#[derive(Input)] #[input(kind = "g8.grade-compare.v1")]
struct CompareQ { edition: String, #[input(upstream)] model: Attestation<EditionQ, Grade>, #[input(upstream)] human: Attestation<EditionQ, Grade> }
#[derive(Input)] #[input(kind = "g8.grader-agreement.v1")]
struct AgreementQ { grader: String, tolerance: u64, #[input(upstream, set)] cases: Vec<Attestation<CompareQ, u64>> }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
struct Agreement { within: u64, total: u64 }
#[derive(Input)] #[input(kind = "g8.grader-trust.v1")]
struct TrustQ { grader: String, min_permille: u64, #[input(upstream)] agreement: Attestation<AgreementQ, Agreement> }
#[derive(Input)] #[input(kind = "g8.usable-grade.v1")]
struct UsableQ { edition: String, #[input(upstream)] grade: Attestation<EditionQ, Grade>, #[input(upstream)] trusted: Attestation<TrustQ, bool> }
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
enum Usable { Score(u64), GraderNotValidated }

const GRADE_V1: &str = "Grade this edition 0-100 for the it factor.";
const GRADE_V2: &str = "Grade this edition 0-100 for the it factor. Penalise filler.";

fn grader(prompt: &'static str) -> Attestor<EditionQ, Grade> {
    Attestor::model(ORIGIN, Model { name: "edition-grader", model: "judge-model-2026-06-01", prompt, schema: r#"{"score":"int 0-100"}"#, params: &[("temperature", "0"), ("seed", "7")] }).unwrap()
}

fn main() {
    let out = format!("{}/p4.json", std::env::var("CARGO_TARGET_DIR").unwrap());
    let delta = |db: &Db, b: &std::collections::BTreeMap<String, u64>| db.calls.iter().filter(|(k, v)| b.get(*k) != Some(*v)).map(|(k, v)| format!("{k}+{}", v - b.get(k).copied().unwrap_or(0))).collect::<Vec<_>>().join(" ");

    // ---------- place ----------
    let normalise = |v: &str| Function::new(ORIGIN, "normalise-place", v, |q: &NormQ| {
        let n: String = q.raw.to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
        if n.is_empty() { Answer::NotGiven { detail: "empty after normalising".into() } } else { Answer::Given(n.replace("st ", "saint ").replace("lake ", "")) }
    }).unwrap();
    let alias_fn = Function::new(ORIGIN, "alias-lookup", "1", |q: &AliasQ| match q.norm.given() {
        None => Answer::NotGiven { detail: "no normal form".into() },
        Some(n) => Answer::Given(q.aliases.value().iter().find(|(k, _)| k == n).map(|(_, v)| AliasHit::Hit(v.clone())).unwrap_or(AliasHit::Miss)),
    }).unwrap();
    let vendor = |v: &str| -> Attestor<VendorQ, Place> { Attestor::service(ORIGIN, "geocoder", v).unwrap() };
    let person: Attestor<FixQ, Place> = Attestor::human(ORIGIN, "ana", "place-guide-1").unwrap();
    let precedence = Function::new(ORIGIN, "place-precedence", "1", |q: &FinalPlaceQ| {
        if let Some(p) = q.person.as_ref().and_then(|p| p.given()) { return Answer::Given(p.id.clone()); }
        if let Some(AliasHit::Hit(id)) = q.alias.given() { return Answer::Given(id.clone()); }
        match q.vendor.as_ref().and_then(|v| v.given()) { Some(p) => Answer::Given(p.id.clone()), None => Answer::NotGiven { detail: "nobody knows this place".into() } }
    }).unwrap();
    let tagger: Attestor<RegionQ, String> = Attestor::model(ORIGIN, Model { name: "region-tagger", model: "tag-model-2026-06-01", prompt: TAG_PROMPT, schema: "text", params: &[] }).unwrap();

    let aliases_v = |rows: &[(&str, &str)], label: &str| Versioned::new("aliases", label, rows.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>()).unwrap();
    let raws = ["St. Paul, MN", "Lake Atitlan", "xyzzy"];
    let resolve = |db: &mut Db, vendor_att: &Attestor<VendorQ, Place>, rev: u32, norm_fn: &Function<NormQ, String>, gaz: &str, aliases: &Versioned<Vec<(String, String)>>, outage: bool, tag: &str| {
        let b = db.calls.clone();
        let mut shown = vec![];
        for raw in raws {
            let nq = NormQ { raw: raw.into() };
            let norm = db.ensure(norm_fn, &nq, "norm", || norm_fn.ask(&nq));
            let aq = AliasQ { raw: raw.into(), norm: norm.clone(), aliases: aliases.clone() };
            let alias = db.ensure(&alias_fn, &aq, "alias", || alias_fn.ask(&aq));
            let vq = VendorQ { raw: raw.into(), norm: norm.clone(), gazetteer: Versioned::new("gazetteer", gaz, ()).unwrap() };
            let v = if matches!(alias.given(), Some(AliasHit::Hit(_))) { None } else if outage { None } else {
                let n = norm.given().cloned().unwrap_or_default();
                Some(db.ensure(vendor_att, &vq, "vendor", || match vendor_stub(&n, rev) {
                    Some(p) => vendor_att.record(&vq, Answer::Given(p)),
                    None => vendor_att.record(&vq, Answer::NotGiven { detail: "no match".into() }),
                }))
            };
            let fq = FinalPlaceQ { raw: raw.into(), alias, vendor: v, person: None };
            let f = db.ensure(&precedence, &fq, "final", || precedence.ask(&fq));
            let rq = RegionQ { story: format!("story about {raw}"), place: f.clone() };
            let r = db.ensure(&tagger, &rq, "region", || tagger.record(&rq, Answer::Given(format!("region-of-{}", f.given().cloned().unwrap_or_default()))));
            shown.push(format!("{raw}->{:?}/{:?}", f.given(), r.given()));
        }
        println!("{tag}: {}\n   calls: {}", shown.join(" | "), delta(db, &b));
    };

    let mut db = Db::default();
    let n1 = normalise("1");
    let al = aliases_v(&[("atitlan", "gn:3598")], "2026-09");
    println!("== place round 1 ==");
    resolve(&mut db, &vendor("geo-api-2026-03"), 0, &n1, "gaz-2026-09", &al, false, "p1");
    db.save(&out);
    let mut db = Db::load(&out);
    println!("== reload ==");
    resolve(&mut db, &vendor("geo-api-2026-03"), 0, &n1, "gaz-2026-09", &al, false, "p1b");
    println!("== vendor API version bump (ids same, coordinates drift) ==");
    resolve(&mut db, &vendor("geo-api-2026-06"), 1, &n1, "gaz-2026-09", &al, false, "p2");
    println!("== vendor gazetteer revision label bump, nothing else ==");
    resolve(&mut db, &vendor("geo-api-2026-06"), 1, &n1, "gaz-2026-10", &al, false, "p3");
    println!("== alias table edited (new row), label NOT bumped ==");
    let al_edit = aliases_v(&[("atitlan", "gn:3598"), ("saint paul mn", "gn:MANUAL")], "2026-09");
    resolve(&mut db, &vendor("geo-api-2026-06"), 1, &n1, "gaz-2026-10", &al_edit, false, "p4");
    println!("== normaliser v2 (same output) ==");
    let n2 = normalise("2");
    resolve(&mut db, &vendor("geo-api-2026-06"), 1, &n2, "gaz-2026-10", &al_edit, false, "p5");

    println!("== a person fixes 'xyzzy' to a real place; then the vendor bumps again ==");
    {
        let fx = FixQ { raw: "xyzzy".into() };
        let fix = person.record(&fx, Answer::Given(Place { id: "gn:42".into(), name: "Xyzzy Hollow".into(), lat: 1.0, lon: 2.0 })).unwrap();
        db.put(&fix, &person);
        let nq = NormQ { raw: "xyzzy".into() };
        let norm = n1.ask(&nq).unwrap();
        let aq = AliasQ { raw: "xyzzy".into(), norm: norm.clone(), aliases: al_edit.clone() };
        let alias = alias_fn.ask(&aq).unwrap();
        let mk = |ver: &str, rev: u32, gaz: &str, db: &mut Db| {
            let v = vendor(ver);
            let vq = VendorQ { raw: "xyzzy".into(), norm: norm.clone(), gazetteer: Versioned::new("gazetteer", gaz, ()).unwrap() };
            let va = db.ensure(&v, &vq, "vendor", || v.record(&vq, Answer::NotGiven { detail: format!("no match @{rev}") }));
            let fq = FinalPlaceQ { raw: "xyzzy".into(), alias: alias.clone(), vendor: Some(va), person: db.current(&person, &fx, "fix").unwrap() };
            db.ensure(&precedence, &fq, "final", || precedence.ask(&fq))
        };
        let f = mk("geo-api-2026-06", 1, "gaz-2026-10", &mut db);
        println!("final with person = {:?}", f.given());
        let b = db.calls.clone();
        let f = mk("geo-api-2026-09", 2, "gaz-2026-10", &mut db);
        println!("after vendor bump (NotGiven words differ but detail is unhashed): final = {:?}, calls: {}", f.given(), delta(&db, &b));
        let person2: Attestor<FixQ, Place> = Attestor::human(ORIGIN, "ana", "place-guide-2").unwrap();
        println!("person's fix under guide-2 current: {}", db.current(&person2, &fx, "fix g2").unwrap().is_some());
    }
    println!("== vendor outage on a fresh run: dependents built with vendor=None ==");
    let mut db_o = Db::default();
    resolve(&mut db_o, &vendor("geo-api-2026-06"), 1, &n1, "gaz-2026-10", &al, true, "o1");
    println!("== vendor back: ==");
    resolve(&mut db_o, &vendor("geo-api-2026-06"), 1, &n1, "gaz-2026-10", &al, false, "o2");

    println!("== vendor answers that cannot be stored ==");
    let v = vendor("geo-api-2026-06");
    let vq = |raw: &str| VendorQ { raw: raw.into(), norm: n1.ask(&NormQ { raw: raw.into() }).unwrap(), gazetteer: Versioned::new("gazetteer", "g", ()).unwrap() };
    let nan = v.record(&vq("a"), Answer::Given(Place { id: "x".into(), name: "x".into(), lat: f64::NAN, lon: 0.0 }));
    println!("NaN lat: {:?} permanent={:?}", nan.as_ref().err().map(|e| e.to_string()), nan.as_ref().err().map(|e| e.is_permanent()));
    let negz = v.record(&vq("b"), Answer::Given(Place { id: "x".into(), name: "x".into(), lat: -0.0, lon: 0.0 }));
    println!("-0.0 lat: ok={}", negz.is_ok());
    let tricky = v.record(&vq("c"), Answer::Given(Place { id: "x".into(), name: "x".into(), lat: 0.1 + 0.2, lon: 1e-7 }));
    println!("0.30000000000000004 lat: ok={}", tricky.is_ok());
    let inf = v.record(&vq("d"), Answer::Given(Place { id: "x".into(), name: "x".into(), lat: f64::INFINITY, lon: 0.0 }));
    println!("inf lat: {:?}", inf.as_ref().err().map(|e| e.to_string()));
    let outage = NoReply::new(std::io::Error::new(std::io::ErrorKind::TimedOut, "geocoder timeout"));
    println!("timeout as NoReply: permanent={}", outage.is_permanent());

    // ---------- edition grader ----------
    println!("\n== edition grader ==");
    let ana: Attestor<EditionQ, Grade> = Attestor::human(ORIGIN, "ana", "edition-guide-1").unwrap();
    let compare = Function::new(ORIGIN, "grade-gap", "1", |q: &CompareQ| match (q.model.given(), q.human.given()) {
        (Some(m), Some(h)) => Answer::Given(m.score.abs_diff(h.score)),
        _ => Answer::NotGiven { detail: "a grade is missing".into() },
    }).unwrap();
    let agree = Function::new(ORIGIN, "grader-agreement", "1", |q: &AgreementQ| {
        let gaps: Vec<u64> = q.cases.iter().filter_map(|c| c.given().copied()).collect();
        if gaps.is_empty() { return Answer::NotGiven { detail: "no gold cases".into() }; }
        Answer::Given(Agreement { within: gaps.iter().filter(|g| **g <= q.tolerance).count() as u64, total: gaps.len() as u64 })
    }).unwrap();
    let trust = Function::new(ORIGIN, "grader-trust", "1", |q: &TrustQ| match q.agreement.given() {
        Some(a) => Answer::Given(a.within * 1000 >= q.min_permille * a.total),
        None => Answer::NotGiven { detail: "no agreement".into() },
    }).unwrap();
    let usable_fn = Function::new(ORIGIN, "usable-grade", "1", |q: &UsableQ| match (q.grade.given(), q.trusted.given()) {
        (Some(g), Some(true)) => Answer::Given(Usable::Score(g.score)),
        (_, Some(false)) => Answer::Given(Usable::GraderNotValidated),
        _ => Answer::NotGiven { detail: "no grade or no trust".into() },
    }).unwrap();

    // 10 gold editions (frozen text hash), human grades fixed; model grades come from the stub
    let eds: Vec<EditionQ> = (0..10).map(|i| EditionQ { edition: format!("ed{i}"), start_day: 20000 + i, end_day: 20000 + i + 1, text_hash: format!("h{i}") }).collect();
    let human_score = |i: u64| 50 + i * 4;
    let model_score = |i: u64, v2: bool| human_score(i) + if i == 3 && !v2 { 30 } else { 2 }; // v1 is badly wrong on one edition

    let pipeline = |db: &mut Db, g: &Attestor<EditionQ, Grade>, v2: bool, h: &Attestor<EditionQ, Grade>, tol: u64, tag: &str, gold: usize| {
        let b = db.calls.clone();
        let mut cases = vec![];
        let mut usable = vec![];
        let mut grades = vec![];
        for (i, e) in eds.iter().enumerate() {
            let mg = db.ensure(g, e, "model-grade", || g.record(e, Answer::Given(Grade { score: model_score(i as u64, v2) })));
            grades.push(mg.clone());
            if i < gold {
                let hg = db.ensure(h, e, "human-grade", || h.record(e, Answer::Given(Grade { score: human_score(i as u64) })));
                let cq = CompareQ { edition: e.edition.clone(), model: mg, human: hg };
                cases.push(db.ensure(&compare, &cq, "gap", || compare.ask(&cq)));
            }
        }
        let aq = AgreementQ { grader: "edition-grader".into(), tolerance: tol, cases };
        let ag = db.ensure(&agree, &aq, "agreement", || agree.ask(&aq));
        let tq = TrustQ { grader: "edition-grader".into(), min_permille: 800, agreement: ag.clone() };
        let t = db.ensure(&trust, &tq, "trust", || trust.ask(&tq));
        for (e, mg) in eds.iter().zip(grades) {
            let uq = UsableQ { edition: e.edition.clone(), grade: mg, trusted: t.clone() };
            usable.push(db.ensure(&usable_fn, &uq, "usable", || usable_fn.ask(&uq)).given().cloned().unwrap());
        }
        println!("{tag}: agreement={:?} trusted={:?} usable[0..3]={:?}\n   calls: {}", ag.given(), t.given(), &usable[..3], delta(db, &b));
    };
    let g1 = grader(GRADE_V1);
    let mut db = Db::default();
    pipeline(&mut db, &g1, false, &ana, 5, "e1", 10);
    let out4 = format!("{}/p4b.json", std::env::var("CARGO_TARGET_DIR").unwrap());
    db.save(&out4); let mut db = Db::load(&out4);
    pipeline(&mut db, &g1, false, &ana, 5, "e1b", 10);
    println!("== grader prompt v2 (fixes edition 3; others say the same) ==");
    let g2 = grader(GRADE_V2);
    pipeline(&mut db, &g2, true, &ana, 5, "e2", 10);
    println!("== tolerance 5 -> 3 (a setting: a different question) ==");
    pipeline(&mut db, &g2, true, &ana, 3, "e3", 10);
    println!("== gold set shrinks to 8 editions ==");
    pipeline(&mut db, &g2, true, &ana, 3, "e4", 8);
    println!("== labeller guidelines bump: every gold label stale ==");
    let ana2: Attestor<EditionQ, Grade> = Attestor::human(ORIGIN, "ana", "edition-guide-2").unwrap();
    pipeline(&mut db, &g2, true, &ana2, 3, "e5", 8);
    println!("== a typo fix in one frozen edition (text_hash moves): the human label does NOT carry ==");
    let mut eds2 = eds.clone_questions();
    eds2[0].text_hash = "h0-fixed".into();
    println!("human gold for fixed edition current: {}  (the label of the old text stays the old question's)", db.current(&ana2, &eds2[0], "gold typo").unwrap().is_some());
    // rationale hashed inside Given: two draws of one grader
    #[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
    struct GradeWithWhy { score: u64, why: String }
    let gw: Attestor<EditionQ, GradeWithWhy> = Attestor::model(ORIGIN, Model { name: "edition-grader-why", model: "judge-model-2026-06-01", prompt: GRADE_V1, schema: "s", params: &[] }).unwrap();
    let d1 = gw.record(&eds[0], Answer::Given(GradeWithWhy { score: 70, why: "tight lede".into() })).unwrap();
    let d2 = gw.record(&eds[0], Answer::Given(GradeWithWhy { score: 70, why: "good lede".into() })).unwrap();
    println!("same score, different rationale inside Given: digests equal = {}", d1.answer_digest() == d2.answer_digest());
    println!("edition id with day window as u64 ints stable: {}", InputId::of(&eds[0]) == InputId::of(&EditionQ { edition: "ed0".into(), start_day: 20000, end_day: 20001, text_hash: "h0".into() }));
}
trait CloneQ { fn clone_questions(&self) -> Vec<EditionQ>; }
impl CloneQ for Vec<EditionQ> { fn clone_questions(&self) -> Vec<EditionQ> { self.iter().map(|e| EditionQ { edition: e.edition.clone(), start_day: e.start_day, end_day: e.end_day, text_hash: e.text_hash.clone() }).collect() } }
