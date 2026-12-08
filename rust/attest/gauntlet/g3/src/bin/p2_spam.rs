// Spam filter, classifier retrained monthly, user "not spam" overrides, folder routing resting on the verdict.
#[path = "../db.rs"]
mod db;
use attest::{origin, Answer, Attestation, Attestor, Encode, Function, Input, InputId, Origin, Rejection, Stored, Upstream, Versioned};
use db::{Db, Lookup};
use serde::{Deserialize, Serialize};

const ORIGIN: Origin = origin!();

#[derive(Input)]
#[input(kind = "mail.message.v1")]
struct Message {
    sender_domain: String,
    body_hash: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)]
enum Verdict { Ham, Spam }

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)]
enum Rep { Blocked, Unknown }

// cheap stage: a function over a blocklist table held in the question.
#[derive(Input)]
#[input(kind = "mail.reputation.v1")]
struct RepQ {
    sender_domain: String,
    #[input(state)]
    blocklist: Versioned<Vec<String>>,
}

#[derive(Input)]
#[input(kind = "mail.final.v1")]
struct FinalQ {
    msg: Message,
    #[input(upstream)]
    rep: Attestation<RepQ, Rep>,
    #[input(upstream)]
    clf: Option<Attestation<Message, Verdict>>,
    #[input(upstream)]
    user: Option<Attestation<Message, Verdict>>,
}

#[derive(Encode, Clone, Copy)]
enum Folder { Inbox, Junk }

#[derive(Input)]
#[input(kind = "mail.route.v1")]
struct RouteQ {
    msg: Message,
    #[input(upstream)]
    verdict: Attestation<FinalQ, Verdict>,
}

fn clf(month: &'static str) -> Attestor<Message, Verdict> {
    Attestor::service(ORIGIN, "spam-clf", month).unwrap()
}
// stub classifier: the month changes a few verdicts
fn stub(month: &str, m: &Message) -> Verdict {
    let h: u32 = m.body_hash.bytes().map(|b| b as u32).sum::<u32>();
    let flip = month != "2026-09" && h % 17 == 0; // ~6% of messages change their mind at each retrain
    if (h % 5 == 0) ^ flip { Verdict::Spam } else { Verdict::Ham }
}

struct Stats { clf_calls: u32, finals: u32, routes: u32 }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rep_fn = Function::new(ORIGIN, "sender-reputation", "1", |q: &RepQ| {
        if q.blocklist.value().iter().any(|d| d == &q.sender_domain) { Answer::Given(Rep::Blocked) } else { Answer::Given(Rep::Unknown) }
    })?;
    // the rule that combines stages is a function over the stage answers, so it only re-runs when a stage's words change
    let fin = Function::new(ORIGIN, "triage-rule", "1", |q: &FinalQ| {
        if let Some(u) = q.user.as_ref().and_then(|u| u.given()) { return Answer::Given(*u); }
        if q.rep.given() == Some(&Rep::Blocked) { return Answer::Given(Verdict::Spam); }
        match q.clf.as_ref().and_then(|c| c.given()) { Some(v) => Answer::Given(*v), None => Answer::NotGiven { detail: "no classifier".into() } }
    })?;
    let route = Function::new(ORIGIN, "route", "1", |q: &RouteQ| Answer::Given(if q.verdict.given() == Some(&Verdict::Spam) { 1u8 } else { 0u8 }))?;
    let _ = Folder::Inbox; let _ = Folder::Junk;
    let user_label: Attestor<Message, Verdict> = Attestor::human(ORIGIN, "user:42", "mailbox-labels-v1")?;

    let blocklist = |label: &'static str, domains: &[&str]| Versioned::new("blocklist", label, domains.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let msgs: Vec<Message> = (0..200).map(|i| Message { sender_domain: format!("d{}.example", i % 20), body_hash: format!("h{i:04}") }).collect();

    let mut db = Db::default();
    let pass = |month: &'static str, bl: Versioned<Vec<String>>, db: &mut Db, user: &[(usize, Attestation<Message, Verdict>)]| -> Result<Stats, Box<dyn std::error::Error>> {
        let c = clf(month);
        let mut st = Stats { clf_calls: 0, finals: 0, routes: 0 };
        for (i, m) in msgs.iter().enumerate() {
            let mq = || Message { sender_domain: m.sender_domain.clone(), body_hash: m.body_hash.clone() };
            let rq = RepQ { sender_domain: m.sender_domain.clone(), blocklist: bl.clone() };
            let rep = match db.get(&rep_fn, &rq) { Lookup::Current(a) => a, _ => { let a = rep_fn.ask(&rq)?; db.put(&a); a } };
            let clf_a = match db.get(&c, &mq()) { Lookup::Current(a) => a, _ => { st.clf_calls += 1; let a = c.record(&mq(), Answer::Given(stub(month, m)))?; db.put(&a); a } };
            let u = user.iter().find(|(j, _)| *j == i).map(|(_, a)| a.clone());
            let fq = FinalQ { msg: mq(), rep, clf: Some(clf_a), user: u };
            let f = match db.get(&fin, &fq) { Lookup::Current(a) => a, _ => { st.finals += 1; let a = fin.ask(&fq)?; db.put(&a); a } };
            let rq = RouteQ { msg: mq(), verdict: f };
            match db.get(&route, &rq) { Lookup::Current(_) => {}, _ => { st.routes += 1; let a = route.ask(&rq)?; db.put(&a); } }
        }
        Ok(st)
    };
    let p = |label: &str, s: Stats| println!("{label}: clf calls {}, final recomputed {}, route recomputed {}", s.clf_calls, s.finals, s.routes);

    p("sept first", pass("2026-09", blocklist("bl-1", &["d3.example"])?, &mut db, &[])?);
    p("sept again", pass("2026-09", blocklist("bl-1", &["d3.example"])?, &mut db, &[])?);
    p("oct retrain", pass("2026-10", blocklist("bl-1", &["d3.example"])?, &mut db, &[])?);
    p("blocklist label bump, identical contents", pass("2026-10", blocklist("bl-2", &["d3.example"])?, &mut db, &[])?);
    p("blocklist + 1 domain", pass("2026-10", blocklist("bl-3", &["d3.example", "d4.example"])?, &mut db, &[])?);
    p("label reused for different contents", pass("2026-10", blocklist("bl-3", &["d3.example", "d5.example"])?, &mut db, &[])?);

    // user says message 1 is spam although it is ham: a person row, resting on nothing
    let m1 = &msgs[1];
    let mq = Message { sender_domain: m1.sender_domain.clone(), body_hash: m1.body_hash.clone() };
    let lab = user_label.record(&mq, Answer::Given(Verdict::Spam))?;
    db.put(&lab);
    p("user label on msg 1", pass("2026-10", blocklist("bl-3", &["d3.example", "d5.example"])?, &mut db, &[(1, lab.clone())])?);
    p("nov retrain, user label stands", pass("2026-11", blocklist("bl-3", &["d3.example", "d5.example"])?, &mut db, &[(1, lab.clone())])?);

    // user agrees with the model on message 2 (ham): role differs, words same
    let m2 = &msgs[2];
    let mq2 = Message { sender_domain: m2.sender_domain.clone(), body_hash: m2.body_hash.clone() };
    let lab2 = user_label.record(&mq2, Answer::Given(stub("2026-11", m2)))?;
    p("user agrees with model on msg 2", pass("2026-11", blocklist("bl-3", &["d3.example", "d5.example"])?, &mut db, &[(1, lab.clone()), (2, lab2)])?);
    // a ruling on one specific model answer: the role+words live in the basis, so it survives a retrain that says the same thing
    #[derive(Input)]
    #[input(kind = "mail.not-spam-ruling.v1")]
    struct Ruling { of: Message, #[input(upstream)] target: Upstream<Message, Verdict> }
    let ruler: Attestor<Ruling, String> = Attestor::human(ORIGIN, "user:42", "mailbox-rulings-v1")?;
    let sept = clf("2026-09");
    let (mut kept, mut moved, mut total) = (0, 0, 0);
    let mut stored_rulings = vec![];
    for m in msgs.iter().take(60) {
        let mq = || Message { sender_domain: m.sender_domain.clone(), body_hash: m.body_hash.clone() };
        if let Lookup::Current(a) = db.get(&sept, &mq()) {
            let r = Ruling { of: mq(), target: a.other_question() };
            stored_rulings.push((mq(), serde_json::to_string(&ruler.record(&r, Answer::Given("not spam".to_string()))?)?));
        }
    }
    let nov = clf("2026-11");
    for (mq, json) in &stored_rulings {
        total += 1;
        let Lookup::Current(now) = db.get(&nov, mq) else { panic!("nov row missing") };
        let st: Stored<String> = serde_json::from_str(json)?;
        match st.into_current(&ruler, &Ruling { of: Message { sender_domain: mq.sender_domain.clone(), body_hash: mq.body_hash.clone() }, target: now.other_question() }) {
            Ok(_) => kept += 1,
            Err(Rejection::BasisChanged { .. }) => moved += 1,
            Err(_) => panic!("unexpected"),
        }
    }
    println!("rulings written on sept verdicts: {total}; still current in nov: {kept}; basis changed (verdict changed): {moved}");
    // trap from the README: an attestation proven through a RETIRED reader, used to build today's question
    for m in msgs.iter() {
        let mq = || Message { sender_domain: m.sender_domain.clone(), body_hash: m.body_hash.clone() };
        let (Lookup::Current(old), Lookup::Current(new)) = (db.get(&sept, &mq()), db.get(&nov, &mq())) else { continue };
        if old.given() == new.given() { continue; }
        let rq = RepQ { sender_domain: m.sender_domain.clone(), blocklist: blocklist("bl-3", &["d3.example", "d5.example"])? };
        let Lookup::Current(rep) = db.get(&rep_fn, &rq) else { continue };
        let q_new = FinalQ { msg: mq(), rep: rep.clone(), clf: Some(new), user: None };
        let q_old = FinalQ { msg: mq(), rep, clf: Some(old), user: None };
        let served = |q: &FinalQ| match db.get(&fin, q) { Lookup::Current(a) => format!("CURRENT {:?}", a.given()), Lookup::Stale(_) => "stale".into(), _ => "miss".into() };
        println!("sept->nov flip on {}: final rows read with nov verdict: {}; with sept verdict (reader retired): {}", m.body_hash, served(&q_new), served(&q_old));
        break;
    }
    // the same cascade written as a composite: the id carries every stage, so a retrain moves it for every message
    let casc = |m: &'static str| Attestor::<Message, Verdict>::composite(ORIGIN, "cascade", "1", &[*rep_fn.id(), *clf(m).id()]);
    let (c_sep, c_oct) = (casc("2026-09")?, casc("2026-10")?);
    let mut cdb = Db::default();
    for m in msgs.iter() {
        let mq = Message { sender_domain: m.sender_domain.clone(), body_hash: m.body_hash.clone() };
        let a = c_sep.record(&mq, Answer::Given(stub("2026-09", m)))?; cdb.put(&a);
    }
    let stale = msgs.iter().filter(|m| !matches!(cdb.get(&c_oct, &Message { sender_domain: m.sender_domain.clone(), body_hash: m.body_hash.clone() }), Lookup::Current(_))).count();
    println!("composite cascade after retrain: {stale} of {} rows have no current answer (a function-over-upstreams recomputed only the flips)", msgs.len());
    // how many rows is that
    println!("rows: {}", db.0.len());
    let user_guidelines_v2: Attestor<Message, Verdict> = Attestor::human(ORIGIN, "user:42", "mailbox-labels-v2")?;
    println!("user label under guidelines v2 reads: {}", match db.get(&user_guidelines_v2, &mq) { Lookup::Current(_) => "current", Lookup::Miss => "miss (re-ask the user)", Lookup::Stale(_) => "stale", Lookup::Unreadable(_) => "unreadable" });
    let _ = InputId::of(&mq);
    Ok(())
}
