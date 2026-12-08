use attest::{origin, Answer, AnswerDigest, Attestation, Attestor, AttestorId, Function, Input, InputId, Model, NoReply, Origin, Reader, Rejection, Stored, Upstream, Versioned};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;

const ORIGIN: Origin = origin!();

#[derive(Default, Serialize, Deserialize)]
struct Store(BTreeMap<String, String>);
impl Store {
    fn put<I: Input, A: Serialize>(&mut self, a: &Attestation<I, A>) {
        self.0.insert(format!("{}/{}", a.input(), a.attestor()), serde_json::to_string(a).unwrap());
    }
    fn current<I: Input, A: Serialize + DeserializeOwned>(&self, r: &Reader<I, A>, q: &I) -> bool {
        let Some(json) = self.0.get(&format!("{}/{}", InputId::of(q), r.id())) else { return false };
        match serde_json::from_str::<Stored<A>>(json).unwrap().into_current(r, q) {
            Ok(_) => true,
            Err(why) => { println!("      [{}]", why.to_string().chars().take(110).collect::<String>()); false }
        }
    }
}

// ---- questions ----
#[derive(Input)]
#[input(kind = "g7.meeting.summarise.v1")]
struct Summarise { meeting: String, text: String }

#[derive(Input)]
#[input(kind = "g7.meeting.extract.v1")]
struct Extract { meeting: String, #[input(upstream)] summary: Attestation<Summarise, Vec<String>> }

#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
struct Item {
    owner: String,
    task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    due: Option<String>,
}

#[derive(Input)]
#[input(kind = "g7.meeting.owner.v1")]
struct Owner { name: String, #[input(state)] directory: Versioned<Option<String>> }

#[derive(Input)]
#[input(kind = "g7.meeting.review.v1")]
struct Review {
    of_input: InputId,
    of_attestor: AttestorId,
    of_answer: AnswerDigest,
    item: u64,
    #[input(upstream)]
    target: Upstream<Extract, Vec<Item>>,
}
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
struct Verdict { item: u64, keep: bool }

#[derive(Input)]
#[input(kind = "g7.meeting.final.v1")]
struct Final {
    meeting: String,
    #[input(upstream)] items: Attestation<Extract, Vec<Item>>,
    #[input(upstream)] owners: Vec<Attestation<Owner, String>>,
    #[input(upstream, set)] reviews: Vec<Attestation<Review, Verdict>>,
}
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
struct Done { handle: String, task: String }

// ---- attestors ----
const SUM_V1: &str = "Summarise the meeting in bullets.";
const SUM_V2: &str = "Summarise the meeting in at most 5 bullets, neutral tone.";
fn summariser(p: &'static str) -> Attestor<Summarise, Vec<String>> {
    Attestor::model(ORIGIN, Model { name: "summariser", model: "stub-sum-2026-02-01", prompt: p, schema: r#"{"type":"array","items":"string"}"#, params: &[("temperature", "0.2"), ("render", "1")] }).unwrap()
}
const EXT: &str = "List action items as {owner, task, due?}.";
fn extractor(model: &'static str) -> Attestor<Extract, Vec<Item>> {
    Attestor::model(ORIGIN, Model { name: "action-extractor", model, prompt: EXT, schema: "json", params: &[] }).unwrap()
}
fn stub_sum(text: &str, variant: u8) -> Answer<Vec<String>> {
    if text.trim().is_empty() { return Answer::NotGiven { detail: "empty transcript".into() }; }
    let mut v: Vec<String> = text.split('.').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if variant == 1 { v = v.iter().map(|s| s.to_uppercase()).collect(); }
    Answer::Given(v)
}
fn stub_extract(s: &Attestation<Summarise, Vec<String>>) -> Answer<Vec<Item>> {
    let Some(b) = s.given() else { return Answer::NotGiven { detail: "no summary".into() } };
    Answer::Given(b.iter().filter_map(|l| {
        let low = l.to_lowercase();
        let (who, rest) = low.split_once(" will ")?;
        let due = rest.split_once(" by ").map(|(_, d)| d.to_string());
        Some(Item { owner: who.to_string(), task: rest.split(" by ").next()?.to_string(), due })
    }).collect())
}
fn owner_fn(v: &str) -> Function<Owner, String> {
    Function::new(ORIGIN, "owner-lookup", v, |q: &Owner| match q.directory.value() {
        Some(h) => Answer::Given(h.clone()),
        None => Answer::NotGiven { detail: format!("{} is not in the directory", q.name) },
    }).unwrap()
}
fn assemble() -> Function<Final, Vec<Done>> {
    Function::new(ORIGIN, "assemble", "1", |q: &Final| {
        let (Some(items), true) = (q.items.given(), q.owners.len() == q.items.given().map_or(0, |i| i.len())) else {
            return Answer::NotGiven { detail: "no items".into() };
        };
        let dropped: Vec<u64> = q.reviews.iter().filter_map(|r| r.given()).filter(|v| !v.keep).map(|v| v.item).collect();
        Answer::Given(items.iter().enumerate().filter(|(i, _)| !dropped.contains(&(*i as u64)))
            .map(|(i, it)| Done { handle: q.owners[i].given().cloned().unwrap_or_else(|| format!("?{}", it.owner)), task: it.task.clone() }).collect())
    }).unwrap()
}

fn dir(rev: &str, who: &str) -> Versioned<Option<String>> {
    let h = [("ana", "ana@corp"), ("bo", "bo@corp")].iter().find(|(n, _)| *n == who).map(|(_, h)| h.to_string());
    Versioned::new("directory", rev, h).unwrap()
}

const T1: &str = "Ana will draft the budget by friday. Bo will book the room. We talked about lunch.";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut st = Store::default();
    let (s1, ex, own, asm) = (summariser(SUM_V1), extractor("stub-ext-2026-02-01"), owner_fn("1"), assemble());
    let sq = Summarise { meeting: "m42".into(), text: T1.into() };

    let sum = s1.record(&sq, stub_sum(T1, 0))?;
    let eq = |s: &Attestation<Summarise, Vec<String>>| Extract { meeting: "m42".into(), summary: s.clone() };
    let items = ex.record(&eq(&sum), stub_extract(&sum))?;
    println!("items: {:?}", items.given());
    let owners: Vec<_> = items.given().unwrap().iter().map(|i| own.ask(&Owner { name: i.owner.clone(), directory: dir("d1", &i.owner) })).collect::<Result<_, _>>()?;
    let fq = |it: &Attestation<Extract, Vec<Item>>, os: &[Attestation<Owner, String>], rs: Vec<Attestation<Review, Verdict>>| Final { meeting: "m42".into(), items: it.clone(), owners: os.to_vec(), reviews: rs };
    let fin = asm.ask(&fq(&items, &owners, vec![]))?;
    println!("final: {:?}", fin.given());
    for a in [&sum] { st.put(a); } st.put(&items); st.put(&fin);
    for o in &owners { st.put(o); }

    // 1. summariser prompt reworded, says the same words -> nothing below stale
    let s2 = summariser(SUM_V2);
    let sum2 = s2.record(&sq, stub_sum(T1, 0))?;
    println!("1. same summary under new prompt: extract current={} final current={}", st.current(&ex, &eq(&sum2)), st.current(&asm, &fq(&items, &owners, vec![])));
    // the extract question built over the NEW attestation:
    // 2. summariser says different words
    let sum3 = s2.record(&sq, stub_sum(T1, 1))?;
    println!("2. summary words differ: extract current={}", st.current(&ex, &eq(&sum3)));
    // 3. person (priya) drops item 1 -> a Review row; Final rests on it
    let priya: Attestor<Review, Verdict> = Attestor::human(ORIGIN, "priya", "meeting-review-1")?;
    let rq = Review { of_input: *items.input(), of_attestor: *items.attestor(), of_answer: *items.answer_digest(), item: 1, target: items.other_question() };
    let rv = priya.record(&rq, Answer::Given(Verdict { item: 1, keep: false }))?;
    st.put(&rv);
    println!("3. after review: final current(with review)={} final current(without)={}", st.current(&asm, &fq(&items, &owners, vec![rv.clone()])), st.current(&asm, &fq(&items, &owners, vec![])));
    let fin2 = asm.ask(&fq(&items, &owners, vec![rv.clone()]))?; st.put(&fin2);
    println!("   final now: {:?}", fin2.given());
    // 3b. extractor redrawn (a model draw) with same words but different model snapshot -> role same, words same
    let ex2 = extractor("stub-ext-2026-09-01");
    let items_b = ex2.record(&eq(&sum), stub_extract(&sum))?;
    println!("3b. extractor model snapshot bumped, same words: review (resting on target handle) current={}  final current={}",
        st.current(&priya, &Review { of_input: *items_b.input(), of_attestor: *items_b.attestor(), of_answer: *items_b.answer_digest(), item: 1, target: items_b.other_question() }),
        st.current(&asm, &fq(&items_b, &owners, vec![rv.clone()])));
    // 4. directory: Bo leaves (row changes) vs unrelated person added
    println!("4. Bo's row changed: owner(bo) current={}", st.current(&own, &Owner { name: "bo".into(), directory: dir("d2", "zz") }));
    println!("4b. directory rev bumped, Ana's row identical: owner(ana) current={}", st.current(&own, &Owner { name: "ana".into(), directory: dir("d2", "ana") }));
    // 5. owner-lookup code bumped
    println!("5. owner-lookup v2: key present={}", st.current(&owner_fn("2"), &Owner { name: "ana".into(), directory: dir("d1", "ana") }));
    // 6. transcript typo fixed -> new question id; stored by my own record id
    let sq2 = Summarise { meeting: "m42".into(), text: T1.replace("friday", "fryday") };
    println!("6. typo fixed: same id? {}", InputId::of(&sq) == InputId::of(&sq2));
    let by_meeting = serde_json::to_string(&sum)?; // I keyed this row by meeting id "m42"
    match serde_json::from_str::<Stored<Vec<String>>>(&by_meeting)?.into_current(&s1, &sq2) {
        Err(Rejection::WrongInput(_)) => println!("   -> WrongInput (re-ask)"),
        Ok(_) => println!("   -> SERVED CURRENT (bad)"),
        Err(_) => println!("   -> other rejection"),
    }
    // 7. NotGiven path: empty transcript, detail not hashed
    let empty = Summarise { meeting: "m43".into(), text: "".into() };
    let n1 = s1.record(&empty, stub_sum("", 0))?;
    let n2 = s1.record(&empty, Answer::NotGiven { detail: "nothing was said".into() })?;
    println!("7. NotGiven details differ, digests equal? {}", n1.answer_digest() == n2.answer_digest());
    let e_none = ex.record(&eq(&n1), stub_extract(&n1))?;
    println!("   extract over NotGiven summary: {:?}", e_none.answer());
    // 8. refusals
    #[derive(Serialize, Deserialize, PartialEq, Debug)] struct Conf(f64);
    let c: Attestor<Summarise, Conf> = Attestor::service(ORIGIN, "conf", "1")?;
    let nan = c.record(&sq, Answer::Given(Conf(f64::NAN))).err().unwrap();
    println!("8. NaN answer: permanent={}", nan.is_permanent());
    let outage = NoReply::new(std::io::Error::other("503"));
    println!("   outage permanent={}", outage.is_permanent());
    // 9. composite pipeline id moves with a part
    let p1: Attestor<Summarise, Vec<String>> = Attestor::composite(ORIGIN, "meeting-pipeline", "1", &[*s1.id(), *ex.id()])?;
    let p2: Attestor<Summarise, Vec<String>> = Attestor::composite(ORIGIN, "meeting-pipeline", "1", &[*s2.id(), *ex.id()])?;
    println!("9. composite moves with a part: {}", p1.id() != p2.id());
    // 10. JSON file round trip with an optional field omitted
    std::fs::write("meeting_store.json", serde_json::to_string_pretty(&st)?)?;
    let back: Store = serde_json::from_str(&std::fs::read_to_string("meeting_store.json")?)?;
    println!("10. reloaded: final current={}  due-field omitted in a row: {}", back.current(&asm, &fq(&items, &owners, vec![rv.clone()])), back.0.values().any(|r| r.contains("\"owner\":\"bo\",\"task\":\"book the room\"}")));
    Ok(())
}
