// OCR of scanned forms with clerk corrections.
#[path = "../db.rs"]
mod db;
use attest::{crate_name, Answer, Attestation, Attestor, Encode, Function, Question, ModelConfig, CrateName};
use db::{Db, Lookup};
use std::collections::HashMap;

const CRATE: CrateName = crate_name!();

#[derive(Question, Clone)]
#[question(kind = "forms.scan.v1", output = String)]
struct Scan {
    page_hash: String,
    form_type: String,
}

// Adjudication is an answer: the text we trust, resting on the OCR draw and (maybe) a clerk.
#[derive(Question)]
#[question(kind = "forms.resolved.v1", output = String)]
struct Resolved {
    scan: Scan,
    #[question(upstream, about = self.scan)]
    ocr: Attestation<Scan, String>,
    #[question(upstream, about = self.scan)]
    clerk: Option<Attestation<Scan, String>>,
}

#[derive(Encode, Clone, Copy)]
enum Locale {
    UsDot,
    EuComma,
}

#[derive(Question)]
#[question(kind = "forms.total.v1", output = u64)]
struct Total {
    scan: Scan,
    locale: Locale,
    // `Resolved` rests on the OCR and the clerk; naming it by its own field (`scan`) keeps those off this basis,
    // so a clerk who agrees with the OCR still cuts the total off
    #[question(upstream, about = Resolved::named(self.scan.clone()))]
    text: Attestation<Resolved, String>,
}

fn parse_total(t: &Total) -> Answer<u64> {
    let Some(text) = t.text.given() else { return Answer::Declined { detail: "no text".into() } };
    let digits: String = text.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == ',').collect();
    let norm = match t.locale { Locale::UsDot => digits.replace(',', ""), Locale::EuComma => digits.replace('.', "").replace(',', ".") };
    match norm.split_once('.') {
        Some((d, c)) => match (d.parse::<u64>(), c.parse::<u64>()) { (Ok(d), Ok(c)) => Answer::Given(d * 100 + c), _ => Answer::Declined { detail: "bad".into() } },
        None => norm.parse::<u64>().map(|d| Answer::Given(d * 100)).unwrap_or(Answer::Declined { detail: "bad".into() }),
    }
}

const OCR_PROMPT: &str = "Transcribe the form exactly.";
fn ocr_model(rev: &'static str) -> Attestor<Scan, String> {
    Attestor::model(CRATE, ModelConfig { name: "ocr", model: "ocr-vision-2026-05-01", prompt: OCR_PROMPT, schema: "text", prompt_digest: "d", parameters: &[("epoch", rev)] }).unwrap()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ocr = ocr_model("1");
    let clerk: Attestor<Scan, String> = Attestor::human(CRATE, "clerk:alice", "guide-2026-09")?;
    let resolve = Function::new(CRATE, "prefer-clerk", "1", |r: &Resolved| match r.clerk.as_ref().and_then(|c| c.given()) {
        Some(t) => Answer::Given(t.clone()),
        None => r.ocr.given().cloned().map(Answer::Given).unwrap_or(Answer::Declined { detail: "no ocr".into() }),
    })?;
    let total_fn = Function::new(CRATE, "parse-total", "1", parse_total)?;

    // stub vendor
    let stub: std::cell::RefCell<HashMap<&str, &str>> = Default::default();
    stub.borrow_mut().insert("p1", "TOTAL $1,2O4.50"); // letter O for zero
    stub.borrow_mut().insert("p2", "TOTAL $88.00");
    let mut calls = 0u32;
    let mut db = Db::default();
    let ocr_db_calls = |db: &mut Db, ocr: &Attestor<Scan, String>, s: &Scan, calls: &mut u32| -> Attestation<Scan, String> {
        if let Lookup::Current(a) = db.get(ocr, s) { return a; }
        *calls += 1;
        let a = ocr.record(s, Answer::Given(stub.borrow()[s.page_hash.as_str()].to_string())).unwrap();
        db.put(&a);
        a
    };

    // pipeline for a page: returns (amount, how many layers re-ran)
    let run = |db: &mut Db, ocr: &Attestor<Scan, String>, resolve: &Function<Resolved, String>, total_fn: &Function<Total, u64>,
                   page: &str, clerk_row: Option<Attestation<Scan, String>>, calls: &mut u32| -> (Option<u64>, Vec<&'static str>) {
        let mut reran = vec![];
        let s = || Scan { page_hash: page.into(), form_type: "invoice".into() };
        let before = *calls;
        let o = ocr_db_calls(db, ocr, &s(), calls);
        if *calls > before { reran.push("ocr"); }
        let rq = Resolved { scan: s(), ocr: o, clerk: clerk_row };
        let r = match db.get(resolve, &rq) { Lookup::Current(a) => a, other => {
            if let Lookup::Stale(w) = &other { println!("   resolve stale: {w}"); }
            let a = resolve.ask(&rq).unwrap(); db.put(&a); reran.push("resolve"); a } };
        let tq = Total { scan: s(), locale: Locale::UsDot, text: r };
        let t = match db.get(total_fn, &tq) { Lookup::Current(a) => a, other => {
            if let Lookup::Stale(w) = &other { println!("   total stale: {w}"); }
            let a = total_fn.ask(&tq).unwrap(); db.put(&a); reran.push("total"); a } };
        (t.given().copied(), reran)
    };

    println!("-- first run");
    let r = run(&mut db, &ocr, &resolve, &total_fn, "p1", None, &mut calls); println!("p1 {:?}", r);
    let r = run(&mut db, &ocr, &resolve, &total_fn, "p2", None, &mut calls); println!("p2 {:?}", r);
    println!("-- again (nothing should run)");
    let r = run(&mut db, &ocr, &resolve, &total_fn, "p1", None, &mut calls); println!("p1 {:?}", r);

    println!("-- clerk corrects p1 (O -> 0)");
    let s1 = Scan { page_hash: "p1".into(), form_type: "invoice".into() };
    let fix = clerk.record(&s1, Answer::Given("TOTAL $1,204.50".to_string()))?;
    db.put(&fix);
    let r = run(&mut db, &ocr, &resolve, &total_fn, "p1", Some(fix.clone()), &mut calls); println!("p1 {:?}", r);

    println!("-- bump OCR epoch; vendor says same words (stub same) -> early cutoff?");
    let ocr2 = ocr_model("2");
    let r = run(&mut db, &ocr2, &resolve, &total_fn, "p2", None, &mut calls); println!("p2 {:?} (ocr calls total {calls})", r);
    println!("-- p1 again with clerk row, ocr epoch 2: clerk row stays, ocr re-asked");
    let r = run(&mut db, &ocr2, &resolve, &total_fn, "p1", Some(fix.clone()), &mut calls); println!("p1 {:?}", r);

    println!("-- OCR v3 now says different words for p2; downstream must move");
    stub.borrow_mut().insert("p2", "TOTAL $98.00");
    let ocr3 = ocr_model("3");
    let r = run(&mut db, &ocr3, &resolve, &total_fn, "p2", None, &mut calls); println!("p2 {:?}", r);

    println!("-- clerk agrees with the model on p2 (same words): human role differs -> resolve re-asks, total should cut off");
    let s2 = Scan { page_hash: "p2".into(), form_type: "invoice".into() };
    let agree = clerk.record(&s2, Answer::Given("TOTAL $98.00".to_string()))?;
    let r = run(&mut db, &ocr3, &resolve, &total_fn, "p2", Some(agree), &mut calls); println!("p2 {:?}", r);

    println!("-- clerk guideline bump: all labels not current");
    let clerk2: Attestor<Scan, String> = Attestor::human(CRATE, "clerk:alice", "guide-2026-10")?;
    match db.get(&clerk2, &s1) { Lookup::Stale(w) => println!("clerk row now: {w}"), Lookup::Miss => println!("clerk row now: Miss (different key)"), _ => println!("?") }

    println!("-- locale change is a different question");
    let t_eu = Total { scan: s1, locale: Locale::EuComma, text: db_get_resolved(&db, &resolve, &fix, &ocr2)? };
    let us_total = Total { locale: Locale::UsDot, ..Total { scan: Scan { page_hash: "p1".into(), form_type: "invoice".into() }, locale: Locale::UsDot, text: t_eu.text.clone() } };
    println!("us id {} eu id {}", attest::QuestionId::from_question(&us_total)?, attest::QuestionId::from_question(&t_eu)?);

    println!("-- mixup: p1's resolved question built from p2's OCR answer (whole Attestation held; nothing used to check it)");
    {
        let s1 = Scan { page_hash: "p1".into(), form_type: "invoice".into() };
        let s2 = Scan { page_hash: "p2".into(), form_type: "invoice".into() };
        let wrong_ocr = match db.get(&ocr2, &s2) { Lookup::Current(a) => a, _ => unreachable!() };
        let rq = Resolved { scan: s1, ocr: wrong_ocr, clerk: None };
        match resolve.ask(&rq) {
            Ok(a) => println!("accepted; p1 resolved text = {:?}", a.given()),
            Err(e) => println!("REFUSED: {e}"),
        }
    }

    println!("-- store: {} rows", db.0.len());
    // edit a stored row: change the answer in JSON
    let k = format!("{}/{}", attest::QuestionId::from_question(&Scan { page_hash: "p1".into(), form_type: "invoice".into() })?, ocr.id());
    let v = db.0[&k].clone();
    println!("{v}");
    let tampered = v.replacen("1,2O4.50", "9,999.99", 1);
    db.0.insert(k.clone(), tampered);
    let s1 = Scan { page_hash: "p1".into(), form_type: "invoice".into() };
    match db.get(&ocr, &s1) { Lookup::Unreadable(e) => println!("tampered row: unreadable: {e}"), Lookup::Current(_) => println!("tampered row served CURRENT"), Lookup::Stale(w) => println!("stale {w}"), Lookup::Miss => println!("miss (ocr epoch1 key {k})") }
    Ok(())
}

impl Total { fn locale_is_eu(&self) -> bool { matches!(self.locale, Locale::EuComma) } }
fn db_get_resolved(db: &Db, resolve: &Function<Resolved, String>, fix: &Attestation<Scan, String>, ocr: &Attestor<Scan, String>) -> Result<Attestation<Resolved, String>, Box<dyn std::error::Error>> {
    let s = Scan { page_hash: "p1".into(), form_type: "invoice".into() };
    let o = match db.get(ocr, &s) { Lookup::Current(a) => a, _ => return Err("no".into()) };
    let rq = Resolved { scan: s, ocr: o, clerk: Some(fix.clone()) };
    Ok(resolve.ask(&rq)?)
}
