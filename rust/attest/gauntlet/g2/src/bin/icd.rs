//! Medical coding (ICD) with a coder sign-off.
use attest::{
    origin, Answer, Attestation, Attestor, AnswerDigest, AttestorId, Encode, Function, Input, InputId, Model, Origin,
    Reader, Rejection, Stored, Upstream, Versioned,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const ORIGIN: Origin = origin!();

// A clinical note. Patient identity is NOT part of the question (the attestor never reads it).
#[derive(Input)]
#[input(kind = "icd.note.v1")]
struct Note {
    text: String,
    encounter_year: u64,
}

// Model suggests codes. BTreeSet answer is fine as an answer (only Vec/BTreeSet/BTreeMap allowed).
type Codes = BTreeSet<String>;

const SUGGEST_PROMPT: &str = "Suggest ICD-10-CM codes for the note. Return a JSON array of codes.";
const SUGGEST_SCHEMA: &str = r#"{"type":"array","items":{"type":"string"}}"#;

fn suggester(epoch: &'static str) -> Attestor<Note, Codes> {
    Attestor::model(ORIGIN, Model {
        name: "icd-suggest",
        model: "stub-clinical-2026-08-15",
        prompt: SUGGEST_PROMPT,
        schema: SUGGEST_SCHEMA,
        params: &[("temperature", "0"), ("epoch", epoch), ("render", "note-renderer-v3")],
    }).unwrap()
}

// The code table is outside state, small enough to hold as a Versioned value.
#[derive(Encode, Clone)]
struct CodeTable {
    #[input(set)]
    valid: Vec<String>,
    #[input(set)]
    billable: Vec<String>,
}

fn table(rev: &str, valid: &[&str], billable: &[&str]) -> Versioned<CodeTable> {
    Versioned::new("icd10cm", rev, CodeTable {
        valid: valid.iter().map(|s| s.to_string()).collect(),
        billable: billable.iter().map(|s| s.to_string()).collect(),
    }).unwrap()
}

// Function decider: validates a set of codes against the table. Question is the codes + the table.
#[derive(Input)]
#[input(kind = "icd.validate.v1")]
struct Validate {
    #[input(set)]
    codes: Vec<String>,
    #[input(state)]
    table: Versioned<CodeTable>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Issue {
    Unknown(String),
    NotBillable(String),
}

fn validate(q: &Validate) -> Answer<Vec<Issue>> {
    let t = q.table.value();
    let mut out = vec![];
    for c in &q.codes {
        if !t.valid.contains(c) {
            out.push(Issue::Unknown(c.clone()));
        } else if !t.billable.contains(c) {
            out.push(Issue::NotBillable(c.clone()));
        }
    }
    out.sort();
    Answer::Given(out)
}

// A coder reviews the model's suggestion *as validated*. Rests on both answers.
#[derive(Input)]
#[input(kind = "icd.signoff.v1")]
struct SignOffQ {
    of_input: InputId,
    of_attestor: AttestorId,
    of_answer: AnswerDigest,
    #[input(upstream)]
    suggestion: Upstream<Note, Codes>,
    #[input(upstream)]
    validation: Upstream<Validate, Vec<Issue>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum SignOff {
    Approved,
    Amended { codes: BTreeSet<String> },
    Rejected,
}

// Billing line: what is sent. Rests on the sign-off if there is one, else is NotGiven.
#[derive(Input)]
#[input(kind = "icd.claim.v1")]
struct ClaimQ {
    note: Note,
    #[input(upstream)]
    suggestion: Attestation<Note, Codes>,
    #[input(upstream)]
    signoff: Attestation<SignOffQ, SignOff>,
}

fn claim(q: &ClaimQ) -> Answer<Codes> {
    match q.signoff.given() {
        Some(SignOff::Approved) => match q.suggestion.given() {
            Some(c) => Answer::Given(c.clone()),
            None => Answer::NotGiven { detail: "no suggestion".into() },
        },
        Some(SignOff::Amended { codes }) => Answer::Given(codes.clone()),
        Some(SignOff::Rejected) | None => Answer::NotGiven { detail: "not signed off".into() },
    }
}

type Err = Box<dyn std::error::Error>;
type Rows = BTreeMap<String, String>;

fn check<I: Input, A: Serialize + for<'de> Deserialize<'de>>(label: &str, rows: &Rows, q: &I, r: &Reader<I, A>) {
    let key = format!("{}/{}", InputId::of(q), r.id());
    let res = match rows.get(&key) {
        None => "MISS".to_string(),
        Some(j) => match serde_json::from_str::<Stored<A>>(j) {
            Err(e) => format!("UNREADABLE: {e}"),
            Ok(s) => match s.into_current(r, q) {
                Ok(_) => "CURRENT".into(),
                Err(Rejection::BasisChanged { lost, gained, .. }) => format!("BasisChanged lost=[{lost}] gained=[{gained}]"),
                Err(e) => format!("{e}"),
            },
        },
    };
    println!("  {label:<58} {res}");
}
fn put<I: Input, A: Serialize>(rows: &mut Rows, a: &Attestation<I, A>) {
    rows.insert(format!("{}/{}", a.input(), a.attestor()), serde_json::to_string(a).unwrap());
}

fn codes(c: &[&str]) -> Codes {
    c.iter().map(|s| s.to_string()).collect()
}

fn main() -> Result<(), Err> {
    let note = || Note { text: "Pt presents with T2DM w/ neuropathy; HTN.".into(), encounter_year: 2026 };
    let sugg = suggester("1");
    let validate_fn = Function::new(ORIGIN, "icd-validate", "1", validate)?;
    let claim_fn = Function::new(ORIGIN, "claim-lines", "1", claim)?;
    let coder: Attestor<SignOffQ, SignOff> = Attestor::human(ORIGIN, "coder:rivera", "FY2026-guidelines")?;
    let mut rows = Rows::new();

    // 1. model
    let s1 = sugg.record(&note(), Answer::Given(codes(&["E11.40", "I10"])))?;
    put(&mut rows, &s1);

    // 2. function at a version over table rev FY2026
    let t26 = table("FY2026", &["E11.40", "I10", "E11.9"], &["E11.40", "I10", "E11.9"]);
    let vq = |c: &Codes, t: &Versioned<CodeTable>| Validate { codes: c.iter().cloned().collect(), table: t.clone() };
    let v1 = validate_fn.ask(&vq(s1.given().unwrap(), &t26))?;
    put(&mut rows, &v1);
    println!("validation FY2026 = {:?}", v1.given());

    // 3. coder sign-off rests on suggestion + validation
    let so_q = |s: &Attestation<Note, Codes>, v: &Attestation<Validate, Vec<Issue>>| SignOffQ {
        of_input: *s.input(),
        of_attestor: *s.attestor(),
        of_answer: *s.answer_digest(),
        suggestion: s.other_question(),
        validation: v.other_question(),
    };
    let so1 = coder.record(&so_q(&s1, &v1), Answer::Given(SignOff::Approved))?;
    put(&mut rows, &so1);
    let cq = |s: &Attestation<Note, Codes>, so: &Attestation<SignOffQ, SignOff>| ClaimQ { note: note(), suggestion: s.clone(), signoff: so.clone() };
    let c1 = claim_fn.ask(&cq(&s1, &so1))?;
    put(&mut rows, &c1);
    println!("claim = {:?}", c1.given());

    println!("\n[baseline]");
    check("suggest", &rows, &note(), &sugg);
    check("validate", &rows, &vq(s1.given().unwrap(), &t26), &validate_fn);
    check("signoff", &rows, &so_q(&s1, &v1), &coder);
    check("claim", &rows, &cq(&s1, &so1), &claim_fn);

    println!("\n[Oct 1: new fiscal-year table adds unrelated codes]");
    let t27 = table("FY2027", &["E11.40", "I10", "E11.9", "Z99.9"], &["E11.40", "I10", "E11.9", "Z99.9"]);
    check("validate under FY2027", &rows, &vq(s1.given().unwrap(), &t27), &validate_fn);
    let v2 = validate_fn.ask(&vq(s1.given().unwrap(), &t27))?;
    println!("  re-asked validation same digest as before? {}", v2.answer_digest() == v1.answer_digest());
    check("signoff against re-asked validation", &rows, &so_q(&s1, &v2), &coder);
    let so1b = coder.record(&so_q(&s1, &v2), Answer::Given(SignOff::Approved))?; // for later
    let _ = so1b;

    println!("\n[Oct 1: FY2027 retires E11.40 (replaced by E11.40 -> E11.42)]");
    let t27b = table("FY2027", &["E11.42", "I10"], &["E11.42", "I10"]);
    let v3 = validate_fn.ask(&vq(s1.given().unwrap(), &t27b))?;
    println!("  validation now {:?}", v3.given());
    check("signoff against new validation", &rows, &so_q(&s1, &v3), &coder);
    check("claim built from old signoff but suggestion unchanged", &rows, &cq(&s1, &so1), &claim_fn);

    println!("\n[model prompt change, epoch bump, same codes]");
    let sugg2 = suggester("2");
    check("suggest under epoch 2", &rows, &note(), &sugg2);
    let s2 = sugg2.record(&note(), Answer::Given(codes(&["I10", "E11.40"])))?; // BTreeSet: order irrelevant
    println!("  s2 digest == s1 digest? {}", s2.answer_digest() == s1.answer_digest());
    check("validate rebuilt on s2", &rows, &vq(s2.given().unwrap(), &t26), &validate_fn);
    check("signoff rebuilt on s2", &rows, &so_q(&s2, &v1), &coder);
    check("claim rebuilt on s2", &rows, &cq(&s2, &so1), &claim_fn);

    println!("\n[model changes codes]");
    let s3 = sugg2.record(&note(), Answer::Given(codes(&["E11.9", "I10"])))?;
    let v4 = validate_fn.ask(&vq(s3.given().unwrap(), &t26))?;
    check("signoff against new suggestion s3", &rows, &so_q(&s3, &v4), &coder);
    println!("  signoff q for s3 same InputId as for s1? {}", InputId::of(&so_q(&s3, &v4)) == InputId::of(&so_q(&s1, &v1)));
    check("claim rebuilt on s3, old signoff", &rows, &cq(&s3, &so1), &claim_fn);

    println!("\n[coder guidelines FY2027]");
    let coder27: Attestor<SignOffQ, SignOff> = Attestor::human(ORIGIN, "coder:rivera", "FY2027-guidelines")?;
    check("signoff under coder FY2027", &rows, &so_q(&s1, &v1), &coder27);
    // keep old row for display: look it up by role
    let role_key = serde_json::to_string(&coder27.identity().role())?;
    println!("  role json = {role_key}");
    let old: Stored<SignOff> = serde_json::from_str(rows.get(&format!("{}/{}", InputId::of(&so_q(&s1, &v1)), coder.id())).unwrap())?;
    match old.into_current(&coder27, &so_q(&s1, &v1)) {
        Err(Rejection::AttestorChanged(o)) => println!("  old signoff still readable for display: {:?}", o.unverified()),
        _ => println!("  unexpected"),
    }

    println!("\n[sign-off with amendment & rationale]");
    let am = coder.record(&so_q(&s1, &v1), Answer::Given(SignOff::Amended { codes: codes(&["E11.9", "I10"]) }))?;
    let c2 = claim_fn.ask(&cq(&s1, &am))?;
    println!("  claim after amendment = {:?}", c2.given());
    println!("  signoff (approved) and (amended) same row key? {}", format!("{}/{}", so1.input(), so1.attestor()) == format!("{}/{}", am.input(), am.attestor()));
    check("claim built on amended vs stored claim from approved", &rows, &cq(&s1, &am), &claim_fn);

    println!("\n[model refuses (NotGiven); coder codes it by hand]");
    let hard = || Note { text: "illegible".into(), encounter_year: 2026 };
    let sn = sugg.record(&hard(), Answer::NotGiven { detail: "cannot read".into() })?;
    let vn = validate_fn.ask(&Validate { codes: vec![], table: t26.clone() })?;
    let hand = coder.record(&SignOffQ { of_input: *sn.input(), of_attestor: *sn.attestor(), of_answer: *sn.answer_digest(), suggestion: sn.other_question(), validation: vn.other_question() }, Answer::Given(SignOff::Amended { codes: codes(&["R69"]) }))?;
    let cn = claim_fn.ask(&ClaimQ { note: hard(), suggestion: sn.clone(), signoff: hand.clone() })?;
    println!("  claim = {:?}", cn.given());

    println!("\n[patient-irrelevant change vs. relevant change in the note]");
    let n2 = Note { text: "Pt presents with T2DM w/ neuropathy; HTN.".into(), encounter_year: 2027 };
    check("suggest with encounter_year=2027", &rows, &n2, &sugg);

    println!("\n[sign-off with no of_attestor field (the upstream basis already names the role)]");
    #[derive(Input)]
    #[input(kind = "icd.signoff-by-role.v1")]
    struct SignOffR {
        of_input: InputId,
        of_answer: AnswerDigest,
        #[input(upstream)]
        suggestion: Upstream<Note, Codes>,
    }
    let coder_r: Attestor<SignOffR, SignOff> = Attestor::human(ORIGIN, "coder:rivera", "FY2026-guidelines")?;
    let sor = |a: &Attestation<Note, Codes>, _who: &Reader<Note, Codes>| SignOffR { of_input: *a.input(), of_answer: *a.answer_digest(), suggestion: a.other_question() };
    let r1 = coder_r.record(&sor(&s1, &sugg), Answer::Given(SignOff::Approved))?;
    put(&mut rows, &r1);
    check("by-role signoff, suggester epoch 1", &rows, &sor(&s1, &sugg), &coder_r);
    check("by-role signoff, suggester epoch 2, same words", &rows, &sor(&s2, &sugg2), &coder_r);
    check("by-role signoff, suggester epoch 2, other words", &rows, &sor(&s3, &sugg2), &coder_r);

    println!("\n[stored form]");
    println!("{}", rows.values().find(|j| j.contains("signoff") || j.contains("upstream\":[{")).unwrap());
    // u64 -> i64 / u32 widths
    let sj = serde_json::to_string(&c1)?;
    let reread: Stored<BTreeSet<String>> = serde_json::from_str(&sj)?;
    println!("  reread claim ok: {}", reread.into_current(&claim_fn, &cq(&s1, &so1)).is_ok());

    // A Vec<String> vs BTreeSet<String> answer type read-compat (documented: both serialize as arrays)
    let sj = serde_json::to_string(&s1)?;
    let as_vec: Result<Stored<Vec<String>>, _> = serde_json::from_str(&sj);
    println!("  suggestion row read as Vec<String> instead of BTreeSet: {}", match as_vec { Ok(_) => "parsed (digest-checked?)".to_string(), Err(e) => format!("refused: {e}") });
    Ok(())
}
