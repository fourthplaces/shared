//! Insurance quote from a versioned pricing service.
use attest::{
    crate_name, Answer, AnswerDigest, Attestation, Attestor, AttestorId, Encode, Function, Question, QuestionId, ModelConfig,
    CrateName, Reader, Rejection, Stored, Versioned,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CRATE: CrateName = crate_name!();

// Money is integer cents, newtyped. Encode so it can sit in a question; Serialize so it can be an answer.
#[derive(Encode, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
struct Cents(u64);

#[derive(Question, Clone)]
#[question(kind = "quote.applicant.v1", output = ())]
struct Applicant {
    age: u64,
    zip: String,
    vehicle_year: u64,
    annual_miles: u64,
}

// ---- 1. the pricing service (a vendor at a version): base premium for an applicant on a rate day
#[derive(Question, Clone)]
#[question(kind = "quote.rate.v1", output = Premium)]
struct RateQ {
    applicant: Applicant,
    #[question(state)]
    rate_day: Versioned<()>,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Premium {
    base: Cents,
}

// A question names its answer type. The sections of `main` that read one stored row as another answer type (a later build that changed `Output`)
// write the question again as that build would: same kind, same fields (so the same id), another `output`. One block each, because two
// definitions of one kind in a scope do not compile.
macro_rules! rate_as {
    ($out:ty) => {
        #[derive(Question, Clone)]
        #[question(kind = "quote.rate.v1", output = $out)]
        struct RateQ {
            applicant: Applicant,
            #[question(state)]
            rate_day: Versioned<()>,
        }
    };
}

// ---- 2. a model reads underwriter notes
#[derive(Question, Clone)]
#[question(kind = "quote.notes.v1", output = Tier)]
struct NotesQ {
    notes: String,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum Tier {
    Standard,
    Elevated,
    Decline,
}
const TIER_PROMPT: &str = "Read the underwriter notes and answer one of Standard, Elevated, Decline.";

// ---- 3. a function at a version: eligibility. The thresholds are fields of the question.
#[derive(Question, Clone)]
#[question(kind = "quote.eligibility.v1", output = Eligibility)]
struct EligQ {
    applicant: Applicant,
    min_age: u64,
    max_miles: u64,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum Eligibility {
    Eligible,
    Ineligible(Why),
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
enum Why {
    TooYoung,
    TooManyMiles,
}
fn eligibility(q: &EligQ) -> Answer<Eligibility> {
    if q.applicant.age < q.min_age {
        Answer::Given(Eligibility::Ineligible(Why::TooYoung))
    } else if q.applicant.annual_miles > q.max_miles {
        Answer::Given(Eligibility::Ineligible(Why::TooManyMiles))
    } else {
        Answer::Given(Eligibility::Eligible)
    }
}

// ---- 4. the quote: reads the premium, the tier, the eligibility and the state's tax slice.
#[derive(Encode, Clone)]
struct TaxSlice {
    state: String,
    basis_points: u64,
}
#[derive(Question, Clone)]
#[question(kind = "quote.quote.v1", output = QuoteOut)]
struct QuoteQ {
    applicant: Applicant,
    // [named] the quote did not say which notes the tier was read from, or which thresholds the eligibility used
    notes: NotesQ,
    elig: EligQ,
    #[question(upstream, about = RateQ::named(self.applicant.clone()))]
    premium: Attestation<RateQ, Premium>,
    #[question(upstream, about = self.notes)]
    tier: Attestation<NotesQ, Tier>,
    #[question(upstream, about = self.elig)]
    eligibility: Attestation<EligQ, Eligibility>,
    #[question(state)]
    tax: Versioned<TaxSlice>,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct QuoteOut {
    total: Cents,
    tier: Tier,
}
fn quote(q: &QuoteQ) -> Answer<QuoteOut> {
    match (q.eligibility.given(), q.premium.given(), q.tier.given()) {
        (Some(Eligibility::Eligible), Some(p), Some(t)) => {
            let mult = match t {
                Tier::Standard => 100,
                Tier::Elevated => 135,
                Tier::Decline => return Answer::Declined { detail: "declined".into() },
            };
            let net = p.base.0 * mult / 100;
            let total = net + net * q.tax.value().basis_points / 10_000;
            Answer::Given(QuoteOut { total: Cents(total), tier: t.clone() })
        }
        (Some(Eligibility::Ineligible(_)), _, _) => Answer::Declined { detail: "ineligible".into() },
        _ => Answer::Declined { detail: "missing question".into() },
    }
}

// ---- 5. underwriter override on one specific quote
#[derive(Question)]
#[question(kind = "quote.override.v1", output = Adjust)]
struct OverrideQ {
    of_input: QuestionId,
    of_attestor: AttestorId,
    of_answer: AnswerDigest,
    #[question(upstream, about = self.of_input)]
    quote: Attestation<QuoteQ, QuoteOut>,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Adjust {
    delta_cents: i64,
}

// ---- 6. the offer: adjudication is an answer resting on the quote and (maybe) an override
#[derive(Question)]
#[question(kind = "quote.offer.v1", output = Cents)]
struct OfferQ {
    applicant: Applicant,
    // [named] the quote's question is named by its own fields (`QuoteQ::named(applicant, notes, elig)`), which the offer therefore has to hold
    notes: NotesQ,
    elig: EligQ,
    #[question(upstream, about = QuoteQ::named(self.applicant.clone(), self.notes.clone(), self.elig.clone()))]
    quote: Attestation<QuoteQ, QuoteOut>,
    // the override must be the override OF THE QUOTE HELD BESIDE IT: built from the quote's own id, digest and attestor
    #[question(upstream, about = OverrideQ { of_input: *self.quote.question(), of_attestor: *self.quote.attestor(), of_answer: *self.quote.answer_digest(), quote: self.quote.clone() })]
    adjust: Option<Attestation<OverrideQ, Adjust>>,
}
fn offer(q: &OfferQ) -> Answer<Cents> {
    let Some(base) = q.quote.given() else { return Answer::Declined { detail: "no quote".into() } };
    let delta = q.adjust.as_ref().and_then(|a| a.given()).map(|a| a.delta_cents).unwrap_or(0);
    Answer::Given(Cents((base.total.0 as i64 + delta) as u64))
}

type Err = Box<dyn std::error::Error>;
#[derive(Default)]
struct Db {
    by_attestor: BTreeMap<(String, String), String>,
    by_role: BTreeMap<(String, String), String>,
}
impl Db {
    fn put<Q: Question, A: Serialize>(&mut self, a: &Attestation<Q, A>, role_json: String) {
        let j = serde_json::to_string(a).unwrap();
        self.by_attestor.insert((a.question().to_string(), a.attestor().to_string()), j.clone());
        self.by_role.insert((a.question().to_string(), role_json), j);
    }
    fn check<Q: Question, A: Serialize + for<'de> Deserialize<'de> + std::fmt::Debug>(&self, label: &str, q: &Q, r: &Reader<Q, A>) {
        let role = serde_json::to_string(&r.identity().role()).unwrap();
        let id = match QuestionId::from_question(q) {
            Ok(id) => id.to_string(),
            Err(e) => {
                println!("  {label:<54} REFUSED, no id: {e}");
                return;
            }
        };
        let out = match self.by_attestor.get(&(id.clone(), r.id().to_string())) {
            Some(j) => match serde_json::from_str::<Stored<A>>(j).map(|s| s.into_current(r, q)) {
                Ok(Ok(_)) => "CURRENT".to_string(),
                Ok(Err(Rejection::BasisChanged { lost, gained, .. })) => format!("BasisChanged lost=[{lost}] gained=[{gained}]"),
                Ok(Err(e)) => e.to_string(),
                Err(e) => format!("UNREADABLE {e}"),
            },
            None => match self.by_role.get(&(id, role)) {
                Some(j) => match serde_json::from_str::<Stored<A>>(j).map(|s| s.into_current(r, q)) {
                    Ok(Err(Rejection::AttestorChanged(old))) => format!("MISS (old row for role shows {:?})", old.unverified()),
                    Ok(Err(e)) => format!("MISS then {e}"),
                    Ok(Ok(_)) => "?? current under other key".into(),
                    Err(e) => format!("MISS, role row UNREADABLE {e}"),
                },
                None => "MISS (never asked)".into(),
            },
        };
        println!("  {label:<54} {out}");
    }
}
fn role_of<Q: Question, A>(r: &Reader<Q, A>) -> String {
    serde_json::to_string(&r.identity().role()).unwrap()
}

fn rating_api(version: &'static str) -> Attestor<RateQ, Premium> {
    Attestor::service(CRATE, "rating-api", version).unwrap()
}

fn main() -> Result<(), Err> {
    let rating = rating_api("2026.10.1");
    let tier_model: Attestor<NotesQ, Tier> = Attestor::model(CRATE, ModelConfig {
        name: "uw-notes",
        model: "stub-2026-07-01",
        prompt: TIER_PROMPT,
        schema: r#"{"enum":["Standard","Elevated","Decline"]}"#,
        prompt_digest: "d", parameters: &[("temperature", "0")],
    })?;
    let elig_fn = Function::new(CRATE, "eligibility", "1", eligibility)?;
    let quote_fn = Function::new(CRATE, "quote", "1", quote)?;
    let offer_fn = Function::new(CRATE, "offer", "1", offer)?;
    let uw: Attestor<OverrideQ, Adjust> = Attestor::human(CRATE, "uw:12", "uw-manual-2026Q4")?;
    let mut db = Db::default();

    let app = || Applicant { age: 34, zip: "55414".into(), vehicle_year: 2019, annual_miles: 9000 };
    let notes = || NotesQ { notes: "clean record, one at-fault 4 years ago".into() };
    let rate_q = |day: &str| -> Result<RateQ, Err> { Ok(RateQ { applicant: app(), rate_day: Versioned::new("rate-day", day, ())? }) };
    let elig_q = |min_age| EligQ { applicant: app(), min_age, max_miles: 15000 };
    let tax = |bp: u64| Versioned::new("tax-mn", "2026Q4", TaxSlice { state: "MN".into(), basis_points: bp }).unwrap();
    let quote_q_at = |p: &Attestation<RateQ, Premium>, t: &Attestation<NotesQ, Tier>, e: &Attestation<EligQ, Eligibility>, min_age: u64, bp: u64| QuoteQ {
        applicant: app(), notes: notes(), elig: elig_q(min_age), premium: p.clone(), tier: t.clone(), eligibility: e.clone(), tax: tax(bp),
    };
    let quote_q = |p: &Attestation<RateQ, Premium>, t: &Attestation<NotesQ, Tier>, e: &Attestation<EligQ, Eligibility>, bp: u64| quote_q_at(p, t, e, 18, bp);
    let ov_q = |q: &Attestation<QuoteQ, QuoteOut>| OverrideQ { of_input: *q.question(), of_attestor: *q.attestor(), of_answer: *q.answer_digest(), quote: q.clone() };
    let offer_q = |min_age: u64, q: &Attestation<QuoteQ, QuoteOut>, a: Option<&Attestation<OverrideQ, Adjust>>| OfferQ { applicant: app(), notes: notes(), elig: elig_q(min_age), quote: q.clone(), adjust: a.cloned() };

    // outage first: the vendor is down
    let down = Err::<Premium, _>(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "503"));
    // The call failed before there was an answer to record, so `record` is never reached and nothing is stored.
    let r = down.map(|p| rating.record(&rate_q("2026-10-03").unwrap(), Answer::Given(p)));
    println!("outage -> recorded nothing: {}", r.is_err());

    // baseline
    let prem = rating.record(&rate_q("2026-10-03")?, Answer::Given(Premium { base: Cents(120_000) }))?;
    let tier = tier_model.record(&notes(), Answer::Given(Tier::Standard))?;
    let el = elig_fn.ask(&elig_q(18))?;
    let qt = quote_fn.ask(&quote_q(&prem, &tier, &el, 250))?;
    println!("quote = {:?}", qt.given());
    let adj = uw.record(&ov_q(&qt), Answer::Given(Adjust { delta_cents: -5_000 }))?;
    let of = offer_fn.ask(&offer_q(18, &qt, Some(&adj)))?;
    println!("offer = {:?}", of.given());
    db.put(&prem, role_of(&rating));
    db.put(&tier, role_of(&tier_model));
    db.put(&el, role_of(&elig_fn));
    db.put(&qt, role_of(&quote_fn));
    db.put(&adj, role_of(&uw));
    db.put(&of, role_of(&offer_fn));

    println!("\n[baseline]");
    db.check("premium", &rate_q("2026-10-03")?, &rating);
    db.check("quote", &quote_q(&prem, &tier, &el, 250), &quote_fn);
    db.check("override", &ov_q(&qt), &uw);
    db.check("offer", &offer_q(18, &qt, Some(&adj)), &offer_fn);

    println!("\n[the vendor ships 2026.10.2; same premium]");
    let rating2 = rating_api("2026.10.2");
    db.check("premium under 2026.10.2", &rate_q("2026-10-03")?, &rating2);
    let prem2 = rating2.record(&rate_q("2026-10-03")?, Answer::Given(Premium { base: Cents(120_000) }))?;
    db.check("quote rebuilt on prem2", &quote_q(&prem2, &tier, &el, 250), &quote_fn);
    db.check("offer", &offer_q(18, &qt, Some(&adj)), &offer_fn);

    println!("\n[the vendor ships 2026.10.3; new base 126000]");
    let rating3 = rating_api("2026.10.3");
    let prem3 = rating3.record(&rate_q("2026-10-03")?, Answer::Given(Premium { base: Cents(126_000) }))?;
    db.check("quote rebuilt on prem3", &quote_q(&prem3, &tier, &el, 250), &quote_fn);
    let qt3 = quote_fn.ask(&quote_q(&prem3, &tier, &el, 250))?;
    println!("  new quote {:?}", qt3.given());
    db.check("override of OLD quote when quote moved", &ov_q(&qt3), &uw);
    db.check("offer on new quote, old override", &offer_q(18, &qt3, Some(&adj)), &offer_fn);

    println!("\n[an override for quote X applied to quote Y: does anything object?]");
    let honest = offer_fn.ask(&offer_q(18, &qt3, None))?;
    // adj was the underwriter's ruling on the OLD quote
    match offer_fn.ask(&offer_q(18, &qt3, Some(&adj))) {
        Ok(mismatched) => println!("  offer with the old quote's override  = {:?} (asked without complaint)", mismatched.given()),
        Err(e) => println!("  offer with the old quote's override  REFUSED: {e}"),
    }
    println!("  honest offer on new quote            = {:?}", honest.given());
    db.check("that mismatched offer, read back", &offer_q(18, &qt3, Some(&adj)), &offer_fn);
    println!("  adj.question() == QuestionId::from_question(&ov_q(&qt3))? {}  (no hand check needed: the question holds the override of the quote it holds)", adj.question() == &QuestionId::from_question(&ov_q(&qt3))?);

    println!("\n[next day: rate_day moves]");
    db.check("premium on 2026-10-04", &rate_q("2026-10-04")?, &rating);
    println!("  same QuestionId as 10-03? {}", QuestionId::from_question(&rate_q("2026-10-04")?)? == QuestionId::from_question(&rate_q("2026-10-03")?)?);

    println!("\n[tax: MN bps 250 -> 275]");
    db.check("quote at 275bp", &quote_q(&prem, &tier, &el, 275), &quote_fn);
    println!("[tax: unrelated ZIP's slice changes -> not in our question at all]");
    println!("  (we hold only the MN slice, so nothing to check)");

    println!("\n[eligibility threshold: min_age 18 -> 21 (different question) and age 34 stays eligible]");
    db.check("eligibility min_age=21", &elig_q(21), &elig_fn);
    let el21 = elig_fn.ask(&elig_q(21))?;
    println!("  same answer digest as min_age=18? {}", el21.answer_digest() == el.answer_digest());
    db.check("quote on eligibility@21 (same words)", &quote_q_at(&prem, &tier, &el21, 21, 250), &quote_fn);

    println!("\n[eligibility code revised to v2]");
    let elig_v2 = Function::new(CRATE, "eligibility", "2", eligibility)?;
    db.check("eligibility v2", &elig_q(18), &elig_v2);

    println!("\n[model re-reads notes: now Elevated]");
    let tier2 = tier_model.record(&notes(), Answer::Given(Tier::Elevated))?;
    db.check("quote with tier2", &quote_q(&prem, &tier2, &el, 250), &quote_fn);
    let qt_e = quote_fn.ask(&quote_q(&prem, &tier2, &el, 250))?;
    println!("  new quote = {:?}", qt_e.given());
    db.check("offer with old override on new quote", &offer_q(18, &qt_e, Some(&adj)), &offer_fn);
    db.check("override targeting the new quote (new row?)", &ov_q(&qt_e), &uw);

    println!("\n[ineligible applicant -> Declined chain]");
    let kid = Applicant { age: 16, ..app() };
    let el_kid = elig_fn.ask(&EligQ { applicant: kid.clone(), min_age: 18, max_miles: 15000 })?;
    println!("  eligibility = {:?}", el_kid.given());
    let prem_kid = rating.record(&RateQ { applicant: kid.clone(), rate_day: Versioned::new("rate-day", "2026-10-03", ())? }, Answer::Given(Premium { base: Cents(120_000) }))?;
    let qk = quote_fn.ask(&QuoteQ { applicant: kid.clone(), notes: notes(), elig: EligQ { applicant: kid.clone(), min_age: 18, max_miles: 15000 }, premium: prem_kid, tier: tier.clone(), eligibility: el_kid, tax: tax(250) })?;
    println!("  quote answer = {:?}", qk.answer());

    println!("\n[Cents vs Dollars: documented hole]");
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct Dollars(u64);
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct PremiumD { base: Dollars }
    let row = serde_json::to_string(&prem)?;
    let as_dollars: Stored<PremiumD> = serde_json::from_str(&row)?;
    {
        rate_as!(PremiumD);
        // the same service, but a reader typed to the other answer: only possible by building a second attestor
        let rating_d: Reader<RateQ, PremiumD> = {
            let a: Attestor<RateQ, PremiumD> = Attestor::service(CRATE, "rating-api", "2026.10.1")?;
            (*a).clone()
        };
        let q = RateQ { applicant: app(), rate_day: Versioned::new("rate-day", "2026-10-03", ())? };
        match as_dollars.into_current(&rating_d, &q) {
            Ok(a) => println!("  120000 cents served as current {:?} dollars", a.given()),
            Err(e) => println!("  refused: {}", e),
        }
    }

    println!("\n[adding an optional field to the answer, service bumped]");
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
    struct PremiumV2 { base: Cents, #[serde(default, skip_serializing_if = "Option::is_none")] discount: Option<Cents> }
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
    struct PremiumV2NoSkip { base: Cents, #[serde(default)] discount: Option<Cents> }
    {
        rate_as!(PremiumV2);
        let v2: Attestor<RateQ, PremiumV2> = Attestor::service(CRATE, "rating-api", "2026.10.4")?;
        let q = RateQ { applicant: app(), rate_day: Versioned::new("rate-day", "2026-10-03", ())? };
        let old: Result<Stored<PremiumV2>, _> = serde_json::from_str(&row);
        match old { Ok(s) => println!("  old row via skip-type: unverified = {:?}; into_current -> {}", s.unverified(), match s.clone().into_current(&v2, &q) { Err(Rejection::AttestorChanged(_)) => "AttestorChanged".into(), Err(e) => e.to_string(), Ok(_) => "current".to_string() }), Err(e) => println!("  skip-type: UNREADABLE {e}") }
    }
    let old: Result<Stored<PremiumV2NoSkip>, _> = serde_json::from_str(&row);
    match old { Ok(s) => println!("  old row via no-skip type: unverified = {:?}", s.unverified()), Err(e) => println!("  no-skip type: UNREADABLE {e}") }

    println!("\n[integer widths]");
    let u32_row = {
        rate_as!(u32);
        let a: Attestor<RateQ, u32> = Attestor::service(CRATE, "width", "1")?;
        let q = RateQ { applicant: app(), rate_day: Versioned::new("rate-day", "2026-10-03", ())? };
        serde_json::to_string(&a.record(&q, Answer::Given(500u32))?)?
    };
    {
        rate_as!(u64);
        let a_u64: Attestor<RateQ, u64> = Attestor::service(CRATE, "width", "1")?;
        let s: Stored<u64> = serde_json::from_str(&u32_row)?;
        let q = RateQ { applicant: app(), rate_day: Versioned::new("rate-day", "2026-10-03", ())? };
        println!("  u32 row read as u64: {}", s.into_current(&a_u64, &q).is_ok());
    }
    {
        rate_as!(i64);
        let a_i64: Attestor<RateQ, i64> = Attestor::service(CRATE, "width", "1")?;
        let s: Stored<i64> = serde_json::from_str(&u32_row)?;
        let q = RateQ { applicant: app(), rate_day: Versioned::new("rate-day", "2026-10-03", ())? };
        println!("  u32 row read as i64: {}", s.into_current(&a_i64, &q).is_ok());
    }

    println!("\n[registry rows]");
    println!("{}", serde_json::to_string(&rating.identity())?);
    println!("{}", serde_json::to_string(&uw.identity())?);
    println!("{}", serde_json::to_string(&quote_fn.identity())?);
    println!("{}", db.by_attestor.values().find(|v| v.contains("\"state\":[{")).unwrap().chars().take(700).collect::<String>());
    Ok(())
}
