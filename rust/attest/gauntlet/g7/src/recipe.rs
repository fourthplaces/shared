use attest::{crate_name, Answer, Attestation, Attestor, Function, Question, QuestionId, ModelConfig, CrateName, Reader, Rejection, Stored, Versioned};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const CRATE: CrateName = crate_name!();

// ---- tiny store: (question, attestor) -> JSON row ----
#[derive(Default, Serialize, Deserialize)]
struct Store(BTreeMap<String, String>);
impl Store {
    fn put<Q: Question, A: Serialize>(&mut self, a: &Attestation<Q, A>) {
        self.0.insert(format!("{}/{}", a.question(), a.attestor()), serde_json::to_string(a).unwrap());
    }
    fn current<Q: Question, A: Serialize + DeserializeOwned>(&self, r: &Reader<Q, A>, q: &Q) -> Option<Attestation<Q, A>> {
        // a question with no id (it holds an answer about the wrong thing) has no row
        let json = self.0.get(&format!("{}/{}", QuestionId::from_question(q).ok()?, r.id()))?;
        let stored: Stored<A> = serde_json::from_str(json).unwrap();
        match stored.into_current(r, q) {
            Ok(a) => Some(a),
            Err(Rejection::BasisChanged { .. }) => { println!("    stale: basis changed"); None }
            Err(_) => { println!("    stale: other"); None }
        }
    }
}

// ---- questions ----
#[derive(Question, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[question(kind = "g7.recipe.line.v1", output = Parsed)]
struct Line { text: String } // normalised (trim+lowercase) by `line()`
fn line(t: &str) -> Line { Line { text: t.trim().to_lowercase() } }

#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
struct Parsed { item: String, grams: u64 }

#[derive(Question)]
#[question(kind = "g7.recipe.kcal.v1", output = u64)]
struct Kcal {
    line: Line,
    #[question(upstream, about = self.line)]
    parsed: Attestation<Line, Parsed>,
    // only the row for the parsed item, not the whole table
    #[question(state)]
    per_100g: Versioned<Option<u64>>,
}

#[derive(Question)]
#[question(kind = "g7.recipe.total.v1", output = u64)]
struct Total {
    recipe: String,
    servings: u64,
    // [evidence] the lines of a recipe are an ordered list; the question names them (`Kcal::named(line)`: the line, not the
    // parse and the table row it rests on), so which lines and how many is in its id
    of: Vec<Line>,
    #[question(upstream, about = self.of.iter().map(|l| Kcal::named(l.clone())).collect::<Vec<_>>())]
    lines: Vec<Attestation<Kcal, u64>>,
}

#[derive(Question)]
#[question(kind = "g7.recipe.total_set.v1", output = u64)]
struct TotalSet {
    recipe: String,
    servings: u64,
    of: BTreeSet<Line>,
    #[question(upstream, about = self.of.iter().map(|l| Kcal::named(l.clone())).collect::<Vec<_>>())]
    lines: AttestSet,
}
type AttestSet = attest::AnswerSet<Attestation<Kcal, u64>>;

const PARSE_V1: &str = "Parse the ingredient line into item and grams.";
const PARSE_V2: &str = "Extract {item, grams} from the ingredient line. Be precise.";
fn parser(prompt: &'static str) -> Attestor<Line, Parsed> {
    Attestor::model(CRATE, ModelConfig { name: "ingredient-parser", model: "stub-model-2026-01-01", prompt, schema: r#"{"item":"string","grams":"int"}"#, prompt_digest: "d", parameters: &[("temperature", "0")] }).unwrap()
}
// stub model; `fudge` makes the 'new prompt' produce different words
fn stub_parse(l: &Line, fudge: u64) -> Answer<Parsed> {
    let mut it = l.text.split_whitespace();
    let qty: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let item = it.last().unwrap_or("").to_string();
    if item.is_empty() { return Answer::Declined { detail: "no item".into() }; }
    Answer::Given(Parsed { item, grams: qty * 100 + fudge })
}

fn kcal_fn(v: &str) -> Function<Kcal, u64> {
    Function::new(CRATE, "kcal", v, |q: &Kcal| match (q.parsed.given(), q.per_100g.value()) {
        (Some(p), Some(k)) => Answer::Given(k * p.grams / 100),
        (Some(_), None) => Answer::Declined { detail: "item not in table".into() },
        (None, _) => Answer::Declined { detail: "no parse".into() },
    }).unwrap()
}
fn total_fn() -> Function<Total, u64> {
    Function::new(CRATE, "total", "1", |q: &Total| {
        let mut sum = 0;
        for l in &q.lines { match l.given() { Some(k) => sum += k, None => return Answer::Declined { detail: "a line has no kcal".into() } } }
        Answer::Given(sum / q.servings.max(1))
    }).unwrap()
}
fn total_set_fn() -> Function<TotalSet, u64> {
    Function::new(CRATE, "total-set", "1", |q: &TotalSet| {
        Answer::Given(q.lines.iter().filter_map(|l| l.given()).sum::<u64>() / q.servings.max(1))
    }).unwrap()
}

fn table(rev: &str, rows: &[(&str, u64)]) -> (String, BTreeMap<String, u64>) {
    (rev.to_string(), rows.iter().map(|(k, v)| (k.to_string(), *v)).collect())
}
fn row(t: &(String, BTreeMap<String, u64>), item: &str) -> Versioned<Option<u64>> {
    Versioned::new("nutrition-table", t.0.clone(), t.1.get(item).copied()).unwrap()
}
fn kq(l: &Line, p: &Attestation<Line, Parsed>, t: &(String, BTreeMap<String, u64>)) -> Kcal {
    let item = p.given().map(|p| p.item.clone()).unwrap_or_default();
    Kcal { line: line(&l.text), parsed: p.clone(), per_100g: row(t, &item) }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut store = Store::default();
    let (p1, kc, tot) = (parser(PARSE_V1), kcal_fn("1"), total_fn());
    let t1 = table("r1", &[("flour", 364), ("sugar", 387), ("salt", 0)]);
    let l_flour = line("  2 cups FLOUR ");
    assert_eq!(QuestionId::from_question(&l_flour)?, QuestionId::from_question(&line("2 cups flour"))?);
    let l_sugar = line("1 cup sugar");
    let l_oil = line("3 tbsp oil"); // not in table

    // model parses
    let pf = p1.record(&l_flour, stub_parse(&l_flour, 0))?;
    let ps = p1.record(&l_sugar, stub_parse(&l_sugar, 0))?;
    let po = p1.record(&l_oil, stub_parse(&l_oil, 0))?;
    let (kf, ks, ko) = (kc.ask(&kq(&l_flour, &pf, &t1))?, kc.ask(&kq(&l_sugar, &ps, &t1))?, kc.ask(&kq(&l_oil, &po, &t1))?);
    println!("kcal flour={:?} sugar={:?} oil={:?}", kf.answer(), ks.answer(), ko.answer());
    for a in [&kf, &ks, &ko] { store.put(a); }
    let totq = |ls: Vec<(&Line, Attestation<Kcal, u64>)>| Total { recipe: "cake".into(), servings: 4, of: ls.iter().map(|(l, _)| (*l).clone()).collect(), lines: ls.into_iter().map(|(_, a)| a).collect() };
    let total = tot.ask(&totq(vec![(&l_flour, kf.clone()), (&l_sugar, ks.clone())]))?;
    store.put(&total);
    println!("total/serving = {:?}", total.given());

    // 1. reworded prompt, same words: early cutoff, nothing stale below
    let p2 = parser(PARSE_V2);
    let pf2 = p2.record(&l_flour, stub_parse(&l_flour, 0))?;
    println!("1. same words under new prompt -> kcal current? {}", store.current(&kc, &kq(&l_flour, &pf2, &t1)).is_some());

    // 2. new prompt says different grams
    let pf3 = p2.record(&l_flour, stub_parse(&l_flour, 50))?;
    println!("2. different words -> kcal current? {}", store.current(&kc, &kq(&l_flour, &pf3, &t1)).is_some());

    // 3. unrelated table row changed (salt) with a new revision label
    let t2 = table("r2", &[("flour", 364), ("sugar", 387), ("salt", 5)]);
    println!("3. unrelated row changed, label bumped -> flour kcal current? {}", store.current(&kc, &kq(&l_flour, &pf, &t2)).is_some());
    // 3b. same label, same row: sanity
    println!("3b. same table -> current? {}", store.current(&kc, &kq(&l_flour, &pf, &t1)).is_some());
    // 3c. the row itself changed under the SAME label
    let t3 = table("r1", &[("flour", 350), ("sugar", 387)]);
    println!("3c. flour row edited, label unchanged -> current? {}", store.current(&kc, &kq(&l_flour, &pf, &t3)).is_some());

    // 4. oil gets added to the table: Declined answer must be stale
    let t4 = table("r3", &[("flour", 364), ("oil", 884)]);
    println!("4. oil added -> oil kcal current? {}", store.current(&kc, &kq(&l_oil, &po, &t4)).is_some());

    // 5. person overrides the parse of flour line
    let dana: Attestor<Line, Parsed> = Attestor::human(CRATE, "dana", "nutrition-guidelines-1")?;
    let pd = dana.record(&l_flour, Answer::Given(Parsed { item: "flour".into(), grams: 240 }))?;
    println!("5. person's parse (different grams) -> kcal current? {}", store.current(&kc, &kq(&l_flour, &pd, &t1)).is_some());
    let pd_same = dana.record(&l_flour, Answer::Given(pf.given().unwrap().clone()))?;
    println!("5b. person agrees with model -> kcal current? {}", store.current(&kc, &kq(&l_flour, &pd_same, &t1)).is_some());

    // 6. kcal function version bump: roles index
    let kc2 = kcal_fn("2");
    println!("6. kcal v2 same key present? {}", store.current(&kc2, &kq(&l_flour, &pf, &t1)).is_some());

    // 7. Total: dependency moved -> total stale
    let kf_new = kc.ask(&kq(&l_flour, &pf3, &t1))?;
    println!("7. total after flour changed -> current? {}", store.current(&tot, &totq(vec![(&l_flour, kf_new), (&l_sugar, ks.clone())])).is_some());
    println!("7b. total, line order swapped -> current? {}", store.current(&tot, &totq(vec![(&l_sugar, ks.clone()), (&l_flour, kf.clone())])).is_some());
    println!("7c. total, unchanged -> current? {}", store.current(&tot, &totq(vec![(&l_flour, kf.clone()), (&l_sugar, ks.clone())])).is_some());

    // 8. duplicate lines: ordered Vec vs `set`
    let tset = total_set_fn();
    let ts1 = tset.ask(&TotalSet { recipe: "cake".into(), servings: 1, of: [l_flour.clone()].into(), lines: [kf.clone()].into_iter().collect() })?;
    store.put(&ts1);
    let dq = TotalSet { recipe: "cake".into(), servings: 1, of: [l_flour.clone(), l_flour.clone()].into_iter().collect(), lines: [kf.clone(), kf.clone()].into_iter().collect() };
    println!("8. `set` Vec: [flour] row vs [flour, flour] question -> served as current? {}  (true answer {:?}, stored {:?})",
        store.current(&tset, &dq).is_some(), tset.ask(&dq)?.given(), ts1.given());
    // same with the ordered Vec
    let t_a = tot.ask(&totq(vec![(&l_flour, kf.clone())]))?; store.put(&t_a);
    println!("8b. ordered Vec: [flour] row vs [flour, flour] -> current? {}", store.current(&tot, &totq(vec![(&l_flour, kf.clone()), (&l_flour, kf.clone())])).is_some());

    // 9. persist, reload
    let dump = serde_json::to_string_pretty(&store)?;
    std::fs::write("recipe_store.json", &dump)?;
    let back: Store = serde_json::from_str(&std::fs::read_to_string("recipe_store.json")?)?;
    println!("9. reloaded {} rows; flour kcal current? {}", back.0.len(), back.current(&kc, &kq(&l_flour, &pf, &t1)).is_some());
    // tamper
    let mut bad = back.0.clone();
    let k = format!("{}/{}", QuestionId::from_question(&kq(&l_flour, &pf, &t1))?, kc.id());
    bad.insert(k.clone(), bad[&k].replace("\"given\":728", "\"given\":999"));
    println!("9b. tampered row read: {:?}", serde_json::from_str::<Stored<u64>>(&bad[&k]).map(|_| ()).map_err(|e| e.to_string().chars().take(60).collect::<String>()));
    // 10. flour question resting on the SUGAR parse (whole-Attestation upstream skips same_question)
    let mixed = kq(&l_flour, &ps, &t1);
    println!("10. mixed-up upstream: flour line over sugar parse -> ask ok? {}; stored flour row current? {}", kc.ask(&mixed).is_ok(), store.current(&kc, &mixed).is_some());
    if let Err(e) = kc.ask(&mixed) { println!("    refused: {e}"); }
    Ok(())
}
