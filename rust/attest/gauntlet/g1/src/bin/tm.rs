//! Translation memory with reviewers.
use attest::{origin, Answer, AnswerDigest, Attestation, Attestor, AttestorId, Encode, Function, Input, InputId, Model, NoReply, Origin, Reader, Rejection, Stored, Upstream, Versioned};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

const ORIGIN: Origin = origin!();

#[derive(Encode, Clone, Debug, PartialEq)]
enum Lang { En, Fr, De }

#[derive(Input, Clone)]
#[input(kind = "g1.tm.segment.v1")]
struct Segment { from: Lang, to: Lang, text: String }

// What the MT model is actually given: the segment plus only the glossary entries that hit this segment.
#[derive(Input, Clone)]
#[input(kind = "g1.tm.mt.v1")]
struct MtAsk {
    segment: Segment,
    #[input(set)]
    glossary_hits: Vec<(String, String)>,
}

// Function: placeholder QA. Reads the translation => hold it whole.
#[derive(Input, Clone)]
#[input(kind = "g1.tm.qa.v1")]
struct Qa { source_text: String, #[input(upstream)] translation: Attestation<MtAsk, String> }

// Reviewer reads the translation (given by MT) and edits or approves. Rests on MT's words.
#[derive(Input, Clone)]
#[input(kind = "g1.tm.review.v1")]
struct Review { segment: Segment, #[input(upstream)] mt: Upstream<MtAsk, String>, #[input(upstream)] qa: Upstream<Qa, bool> }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verdict { Approve, Edit { text: String }, Reject }

// A second reviewer rules on exactly one first-review answer.
#[derive(Input, Clone)]
#[input(kind = "g1.tm.signoff.v1")]
struct Signoff {
    of_input: InputId, of_attestor: AttestorId, of_answer: AnswerDigest,
    #[input(upstream)] first: Upstream<Review, Verdict>,
}

// Publishable TM entry: function over (MT, reviewer verdict, signoffs). Needs BOTH signoffs; order irrelevant.
#[derive(Input, Clone)]
#[input(kind = "g1.tm.entry.v1")]
struct Entry {
    segment: Segment,
    #[input(upstream)] mt: Attestation<MtAsk, String>,
    #[input(upstream)] review: Attestation<Review, Verdict>,
    #[input(upstream, set)] signoffs: Vec<Attestation<Signoff, bool>>,
}

fn mt(epoch: &'static str) -> Attestor<MtAsk, String> {
    Attestor::model(ORIGIN, Model { name: "mt", model: "nmt-2026-02-10", prompt: "Translate the segment; obey the glossary hits.", schema: "text", params: &[("beam", "4"), ("epoch", epoch)] }).unwrap()
}
fn qa(version: &'static str) -> Function<Qa, bool> {
    Function::new(ORIGIN, "placeholder-qa", version, |q: &Qa| {
        match q.translation.given() {
            None => Answer::NotGiven { detail: "no translation to check".into() },
            Some(t) => Answer::Given(q.source_text.matches('{').count() == t.matches('{').count()),
        }
    }).unwrap()
}
fn reviewer(name: &'static str, style: &'static str) -> Attestor<Review, Verdict> { Attestor::human(ORIGIN, name, style).unwrap() }
fn signer(name: &'static str, style: &'static str) -> Attestor<Signoff, bool> { Attestor::human(ORIGIN, name, style).unwrap() }
fn entry(version: &'static str) -> Function<Entry, String> {
    Function::new(ORIGIN, "tm-entry", version, |e: &Entry| {
        let approved = e.signoffs.iter().filter(|s| s.given() == Some(&true)).count();
        if approved < 2 { return Answer::NotGiven { detail: "needs two signoffs".into() }; }
        match e.review.given() {
            Some(Verdict::Approve) => e.mt.given().cloned().map(Answer::Given).unwrap_or(Answer::NotGiven { detail: "no mt".into() }),
            Some(Verdict::Edit { text }) => Answer::Given(text.clone()),
            _ => Answer::NotGiven { detail: "rejected".into() },
        }
    }).unwrap()
}

fn seg(t: &str) -> Segment { Segment { from: Lang::En, to: Lang::Fr, text: t.into() } }
fn glossary(entries: &[(&str, &str)], text: &str) -> Vec<(String, String)> {
    entries.iter().filter(|(k, _)| text.contains(k)).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn show<I: Input, A: Serialize + DeserializeOwned>(tag: &str, row: &str, r: &Reader<I, A>, q: &I) {
    let s: Stored<A> = serde_json::from_str(row).unwrap();
    println!("  {tag}: {}", match s.into_current(r, q) { Ok(_) => "CURRENT".into(), Err(Rejection::AttestorChanged(_)) => "AttestorChanged".into(), Err(Rejection::BasisChanged{..}) => "BasisChanged".into(), Err(e) => format!("other: {e}") });
}

fn refresh<I: Input, A: Serialize + DeserializeOwned>(reader: &Reader<I, A>, rows: &mut HashMap<String, String>, questions: &[I], mut obtain: impl FnMut(&I) -> Result<Attestation<I, A>, NoReply>) -> Result<usize, Box<dyn std::error::Error>> {
    let mut asked = 0;
    for q in questions {
        let key = format!("{}/{}", InputId::of(q), reader.id());
        let current = match rows.get(&key).map(|json| serde_json::from_str::<Stored<A>>(json)) {
            Some(Ok(stored)) => stored.into_current(reader, q).is_ok(),
            _ => false,
        };
        if !current { rows.insert(key, serde_json::to_string(&obtain(q)?)?); asked += 1; }
    }
    Ok(asked)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gloss = [("cart", "panier"), ("order", "commande")];
    let text = "Your {0} cart has {1} items";
    let s = seg(text);
    let ask = MtAsk { segment: s.clone(), glossary_hits: glossary(&gloss, text) };
    let m = mt("1");
    let t1 = m.record(&ask, Answer::Given("Votre panier {0} contient {1} articles".to_string()))?;
    let qf = qa("1");
    let qq = Qa { source_text: text.into(), translation: t1.clone() };
    let qa1 = qf.ask(&qq)?;
    println!("qa: {:?}", qa1.given());

    let marta = reviewer("reviewer:marta", "style-2026-09");
    let rq = Review { segment: s.clone(), mt: t1.same_question(&ask)?, qa: qa1.same_question(&qq)? };
    let r1 = marta.record(&rq, Answer::Given(Verdict::Edit { text: "Votre panier {0} contient {1} articles".into() }))?;
    // two signoffs
    let sig_a = signer("reviewer:jean", "style-2026-09");
    let sig_b = signer("reviewer:lena", "style-2026-09");
    let sq = || Signoff { of_input: *r1.input(), of_attestor: *r1.attestor(), of_answer: *r1.answer_digest(), first: r1.other_question() };
    let sa = sig_a.record(&sq(), Answer::Given(true))?;
    let sb = sig_b.record(&sq(), Answer::Given(true))?;
    println!("signoff question ids equal (same ruling asked of two people): {}", InputId::of(&sq()) == InputId::of(&sq()));
    println!("signoffs rows differ by attestor: {}", sa.attestor() != sb.attestor());

    let ef = entry("1");
    let eq = |sigs: Vec<Attestation<Signoff, bool>>, review: &Attestation<Review, Verdict>, mt: &Attestation<MtAsk, String>| Entry { segment: s.clone(), mt: mt.clone(), review: review.clone(), signoffs: sigs };
    let e1 = ef.ask(&eq(vec![sa.clone(), sb.clone()], &r1, &t1))?;
    println!("TM entry: {:?}", e1.given());
    let row_e1 = serde_json::to_string(&e1)?;
    show("entry, signoff order swapped", &row_e1, &ef, &eq(vec![sb.clone(), sa.clone()], &r1, &t1));
    show("entry with only one signoff", &row_e1, &ef, &eq(vec![sa.clone()], &r1, &t1));
    // jean signs twice
    show("entry with jean twice (lena never signed)", &row_e1, &ef, &eq(vec![sa.clone(), sa.clone()], &r1, &t1));
    println!("entry with jean twice computes: {:?}", ef.ask(&eq(vec![sa.clone(), sa.clone()], &r1, &t1))?.given());

    println!("A. glossary grows with an entry that does not hit this segment");
    let gloss2 = [("cart", "panier"), ("order", "commande"), ("refund", "remboursement")];
    let ask2 = MtAsk { segment: s.clone(), glossary_hits: glossary(&gloss2, text) };
    show("mt row", &serde_json::to_string(&t1)?, &m, &ask2);
    println!("B. glossary changes a hit: cart -> chariot");
    let gloss3 = [("cart", "chariot")];
    let ask3 = MtAsk { segment: s.clone(), glossary_hits: glossary(&gloss3, text) };
    show("mt row", &serde_json::to_string(&t1)?, &m, &ask3);
    println!("   question id moved: {}", InputId::of(&ask) != InputId::of(&ask3));

    println!("C. MT model bump -> same words");
    let m2 = mt("2");
    let t2 = m2.record(&ask, Answer::Given("Votre panier {0} contient {1} articles".to_string()))?;
    show("mt row (the model's own)", &serde_json::to_string(&t1)?, &m2, &ask);
    show("qa row", &serde_json::to_string(&qa1)?, &qf, &Qa { source_text: text.into(), translation: t2.clone() });
    show("review row (human, rests on mt+qa)", &serde_json::to_string(&r1)?, &marta, &Review { segment: s.clone(), mt: t2.same_question(&ask)?, qa: qa1.same_question(&qq)? });
    show("entry row", &row_e1, &ef, &eq(vec![sa.clone(), sb.clone()], &r1, &t2));
    println!("D. MT says different words (a draw)");
    let t3 = m2.record(&ask, Answer::Given("Votre chariot {0} a {1} articles".to_string()))?;
    let qa3 = qf.ask(&Qa { source_text: text.into(), translation: t3.clone() })?;
    show("review row", &serde_json::to_string(&r1)?, &marta, &Review { segment: s.clone(), mt: t3.same_question(&ask)?, qa: qa3.same_question(&Qa { source_text: text.into(), translation: t3.clone() })? });
    show("entry row (still has the human's Edit, but MT moved)", &row_e1, &ef, &eq(vec![sa.clone(), sb.clone()], &r1, &t3));

    println!("E. QA function bump");
    let qf2 = qa("2");
    show("qa row under v2", &serde_json::to_string(&qa1)?, &qf2, &qq);
    let qa_v2 = qf2.ask(&qq)?;
    show("review row after qa v2 says same thing", &serde_json::to_string(&r1)?, &marta, &Review { segment: s.clone(), mt: t1.same_question(&ask)?, qa: qa_v2.same_question(&qq)? });

    println!("F. reviewer style guide bump (marta) => her rows");
    show("marta under style-2026-10", &serde_json::to_string(&r1)?, &reviewer("reviewer:marta", "style-2026-10"), &rq);
    println!("G. source edited (typo fix)");
    let s_edit = seg("Your {0} cart has {1} item");
    let ask_e = MtAsk { segment: s_edit.clone(), glossary_hits: glossary(&gloss, "cart") };
    show("marta's row against the edited segment", &serde_json::to_string(&r1)?, &marta, &Review { segment: s_edit.clone(), mt: t1.other_question(), qa: qa1.other_question() });
    println!("   edited MT question id differs: {}", InputId::of(&ask_e) != InputId::of(&ask));
    println!("H. lang direction swapped en->fr vs fr->en same text differ: {}", InputId::of(&seg("x")) != InputId::of(&Segment { from: Lang::Fr, to: Lang::En, text: "x".into() }));
    println!("   whitespace: 'a  b' vs 'a b' same id? {}", InputId::of(&seg("a  b")) == InputId::of(&seg("a b")));

    println!("I. cross-document reuse: same segment in two documents => same question id => same row");
    println!("   {}", InputId::of(&MtAsk { segment: seg(text), glossary_hits: glossary(&gloss, text) }) == InputId::of(&ask));

    println!("J. stale-while-revalidate via (question, role) index after MT bump");
    let role_json = serde_json::to_string(&m.identity().role())?;
    println!("   role json: {}", role_json);
    let mut by_role: BTreeMap<(String, String), String> = BTreeMap::new();
    by_role.insert((InputId::of(&ask).to_string(), role_json.clone()), serde_json::to_string(&t1)?);
    let role2 = serde_json::to_string(&m2.identity().role())?;
    println!("   role stable across epoch bump: {}", role_json == role2);
    let prev: Stored<String> = serde_json::from_str(&by_role[&(InputId::of(&ask).to_string(), role2)])?;
    match prev.into_current(&m2, &ask) { Err(Rejection::AttestorChanged(old)) => println!("   still showing: {:?}", old.unverified()), _ => println!("   ??") }

    println!("K. bulk: 1000 segments, QA refresh via the README loop");
    let segs: Vec<Qa> = (0..1000).map(|i| {
        let src = format!("Item {i} has {{0}} parts");
        let a = MtAsk { segment: seg(&src), glossary_hits: vec![] };
        let t = m.record(&a, Answer::Given(format!("L'article {i} a {{0}} pièces"))).unwrap();
        Qa { source_text: src, translation: t }
    }).collect();
    let mut rows = HashMap::new();
    println!("   first pass asked {}", refresh(&qf, &mut rows, &segs, |q| qf.ask(q))?);
    println!("   second pass asked {}", refresh(&qf, &mut rows, &segs, |q| qf.ask(q))?);
    // persist & reload
    let path = std::env::temp_dir().join("g1_tm_rows.json");
    std::fs::write(&path, serde_json::to_string(&rows)?)?;
    let mut rows2: HashMap<String, String> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    println!("   after reload asked {}", refresh(&qf, &mut rows2, &segs, |q| qf.ask(q))?);
    println!("   after QA v2 asked {}", refresh(&qf2, &mut rows2, &segs, |q| qf2.ask(q))?);
    println!("   after re-run v2 asked {}", refresh(&qf2, &mut rows2, &segs, |q| qf2.ask(q))?);
    Ok(())
}
