//! Recipe tagger, first built only from the `attest` README and public API, then PORTED (not re-written cold) to the
//! constructor API of revision 2. It is therefore no longer a cold reading of the README: re-run that check with a
//! fresh reader before relying on it.
//! Nothing here is news: an LLM tags recipes vegetarian or not, a pure function
//! computes calories, a human corrects tags, and a prompt change tells us exactly
//! which tags to re-ask.

use attest::{
    crate_name, Answer, Attestation, Attestor, Function, Identity, Question, ModelConfig, RecordFailed, CrateName, Reader, Rejection, Stored, Versioned,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::Cell;
use std::collections::BTreeMap;

const CRATE: CrateName = crate_name!();

// ---------------------------------------------------------------- the answer types

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Tag {
    Vegetarian,
    NotVegetarian,
}

// ---------------------------------------------------------------- questions

/// A recipe as the LLM and the human see it: the QUESTION. Every field of a question is part of
/// it, so my own key for the recipe (it gets edited, its id does not change) cannot live here;
/// it lives in `Recipe`, beside the question.
#[derive(Question, Clone)]
#[question(kind = "recipes.recipe.v1", output = Tag)]
struct RecipeText {
    title: String,
    ingredients: Vec<(String, u64)>, // name -> grams, merged and sorted at construction
    steps: String,
}

#[derive(Clone)]
struct Recipe {
    id: String,
    text: RecipeText,
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

impl Recipe {
    fn new(id: &str, title: &str, lines: &[(&str, u64)], steps: &str) -> Recipe {
        // Repeated lines are summed (two lines of flour are 200g of flour), then sorted, so the
        // ordered list in the question is the same whatever order the lines came in.
        let mut merged: BTreeMap<String, u64> = BTreeMap::new();
        for (name, grams) in lines {
            *merged.entry(squash(name)).or_insert(0) += grams;
        }
        Recipe {
            id: id.into(),
            text: RecipeText { title: squash(title), ingredients: merged.into_iter().collect(), steps: squash(steps) },
        }
    }
}

/// What the calorie function reads: ingredients only. Fixing a typo in the steps
/// must not make a calorie figure look stale, so it is a different question type.
#[derive(Question)]
#[question(kind = "recipes.calories.v1", output = u64)]
struct CalorieQuestion {
    ingredients: Vec<(String, u64)>,
    /// Version of the calorie table the function reads. Must be kept in sync by hand with the
    /// table `Calories::run` actually uses.
    #[question(state)]
    table: Versioned<()>,
}

const CALORIE_TABLE_VERSION: &str = "2026-10";

impl CalorieQuestion {
    fn of(r: &Recipe) -> Self {
        CalorieQuestion {
            ingredients: r.text.ingredients.clone(),
            table: Versioned::new("calorie-table", CALORIE_TABLE_VERSION, ()).expect("a table version"),
        }
    }
}

// ---------------------------------------------------------------- attestor 1: the LLM

const RENDER_VERSION: &str = "render-v1";
const SCHEMA: &str = r#"{"type":"object","properties":{"vegetarian":{"type":"boolean"}},"required":["vegetarian"]}"#;

/// Everything that changes an answer is a field of `ModelConfig`, so the identity cannot forget one. The render version has no
/// slot of its own in a model identity; it is a setting.
fn veg_model(prompt: &'static str) -> Attestor<RecipeText, Tag> {
    Attestor::model(
        CRATE,
        ModelConfig {
            name: "vegetarian",
            model: "stub-llm-2026-10-01",
            prompt,
            schema: SCHEMA,
            prompt_digest: "d", parameters: &[("temperature", "0"), ("render", RENDER_VERSION)],
        },
    )
    .expect("identity")
}

fn render(r: &RecipeText) -> String {
    let lines: Vec<String> = r.ingredients.iter().map(|(n, g)| format!("- {g}g {n}")).collect();
    format!("Title: {}\nIngredients:\n{}\nSteps: {}", r.title, lines.join("\n"), r.steps)
}

#[derive(Deserialize)]
struct Reply {
    vegetarian: Option<bool>,
    refusal: Option<String>,
}

fn parse_reply(text: &str) -> Answer<Tag> {
    match serde_json::from_str::<Reply>(text) {
        Ok(Reply { vegetarian: Some(true), .. }) => Answer::Given(Tag::Vegetarian),
        Ok(Reply { vegetarian: Some(false), .. }) => Answer::Given(Tag::NotVegetarian),
        Ok(Reply { refusal: Some(why), .. }) => {
            Answer::Declined { detail: why }
        }
        Ok(_) | Err(_) => Answer::Declined { detail: format!("reply did not match schema: {text:.60}") },
    }
}

/// The LLM stub. Behaviour depends on the prompt so a prompt change visibly
/// changes some answers.
struct StubLlm {
    calls: Cell<u32>,
}

impl StubLlm {
    fn complete(&self, prompt: &str, user: &str) -> Result<String, String> {
        self.calls.set(self.calls.get() + 1);
        let user = &user.to_lowercase();
        if user.contains("title: outage") {
            return Err("503 from provider".into());
        }
        if user.contains("title: forbidden") {
            return Ok(r#"{"refusal":"cannot help with that"}"#.into());
        }
        if user.contains("title: mystery") {
            return Ok("sure! it looks vegetarian to me".into());
        }
        let strict = prompt.contains("strict");
        let meat = ["beef", "chicken", "pork", "bacon"];
        let hidden = ["fish sauce", "anchovies", "gelatin", "lard"];
        let veg = !meat.iter().any(|m| user.contains(m)) && !(strict && hidden.iter().any(|h| user.contains(h)));
        Ok(format!(r#"{{"vegetarian":{veg}}}"#))
    }
}

const PROMPT_V1: &str = "Decide whether the recipe is vegetarian. Reply with JSON {\"vegetarian\": bool}.";
const PROMPT_V2: &str = "Decide whether the recipe is vegetarian, strict: fish sauce, anchovies, gelatin and lard count as non-vegetarian. Reply with JSON {\"vegetarian\": bool}.";

/// The prompt that is sent is the very `const` the identity was built from.
struct Tagger {
    prompt: &'static str,
    attestor: Attestor<RecipeText, Tag>,
}

impl Tagger {
    fn new(prompt: &'static str) -> Tagger {
        Tagger { prompt, attestor: veg_model(prompt) }
    }
    fn ask(&self, llm: &StubLlm, r: &Recipe) -> Result<Attestation<RecipeText, Tag>, AskFailed> {
        let text = llm.complete(self.prompt, &render(&r.text)).map_err(AskFailed::Outage)?;
        self.attestor.record(&r.text, parse_reply(&text)).map_err(AskFailed::Refused)
    }
}

/// This crate's own error for its own call: the library runs no call, so an outage never reaches `record` and has no type there.
enum AskFailed {
    Outage(String),
    Refused(RecordFailed),
}

impl std::fmt::Display for AskFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AskFailed::Outage(why) => write!(f, "no attestation was produced: {why}"),
            AskFailed::Refused(e) => e.fmt(f),
        }
    }
}

// ---------------------------------------------------------------- attestor 2: calories

fn calories(version: &str) -> Function<CalorieQuestion, u64> {
    Function::new(CRATE, "recipe-calories", version, kcal).expect("identity")
}

fn kcal_per_100g(name: &str) -> Option<u64> {
    Some(match name {
        "lentils" => 116,
        "onion" => 40,
        "carrot" => 41,
        "beef" => 250,
        "potato" => 77,
        "rice noodles" => 109,
        "fish sauce" => 35,
        "egg" => 143,
        "tofu" => 76,
        "lettuce" => 15,
        "anchovies" => 210,
        "parmesan" => 431,
        "bread" => 265,
        "gelatin" => 335,
        "sugar" => 387,
        "flour" => 364,
        "cocoa" => 228,
        "butter" => 717,
        _ => return None,
    })
}

fn kcal(q: &CalorieQuestion) -> Answer<u64> {
    let mut total = 0;
    for (name, grams) in &q.ingredients {
        match kcal_per_100g(name) {
            Some(k) => total += grams * k / 100,
            None => {
                // No category for "the question lacked what I needed"; this is a refusal to answer.
                return Answer::Declined { detail: format!("no calorie data for `{name}`") };
            }
        }
    }
    Answer::Given(total)
}

// ---------------------------------------------------------------- attestor 3: a human

const GUIDELINES: &str = "veg-guidelines-v1";

fn human_veg(labeller: &str) -> Attestor<RecipeText, Tag> {
    Attestor::human(CRATE, labeller, GUIDELINES).expect("identity")
}

// ---------------------------------------------------------------- my storage (the library has none)

#[derive(Serialize, Deserialize, Default)]
struct Db {
    /// "recipe_id/slot" -> the attestation exactly as the library serialized it.
    /// Keyed by recipe + role, not by question id, because model, human and function all
    /// answer questions about the same recipe.
    rows: BTreeMap<String, Value>,
    /// AttestorId -> Identity as JSON. `Identity` cannot be deserialized, so this is
    /// the only way to answer "which prompt / which labeller was that?".
    deciders: BTreeMap<String, Value>,
}

#[derive(Clone, Copy)]
enum Slot {
    Model,
    Human,
    Calories,
}

impl Slot {
    fn name(self) -> &'static str {
        match self {
            Slot::Model => "model",
            Slot::Human => "human",
            Slot::Calories => "calories",
        }
    }
}

impl Db {
    fn key(recipe_id: &str, slot: Slot) -> String {
        format!("{recipe_id}/{}", slot.name())
    }

    fn put<Q: Question>(&mut self, recipe_id: &str, slot: Slot, a: &Attestation<Q, impl Serialize>, identity: &Identity) {
        self.deciders.insert(a.attestor().to_string(), serde_json::to_value(identity).expect("identity"));
        self.rows.insert(Db::key(recipe_id, slot), serde_json::to_value(a).expect("attestation"));
    }

    fn get<A: serde::de::DeserializeOwned + Serialize>(&self, recipe_id: &str, slot: Slot) -> Result<Option<Stored<A>>, String> {
        match self.rows.get(&Db::key(recipe_id, slot)) {
            None => Ok(None),
            Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| e.to_string()),
        }
    }

    fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("db")
    }

    fn from_json(s: &str) -> Db {
        serde_json::from_str(s).expect("db json")
    }
}

// ---------------------------------------------------------------- currency, as my app needs it

enum Check<Q: Question, A> {
    Missing,
    Current(Attestation<Q, A>),
    /// A different attestor gave it (prompt/model/code changed).
    Stale(Stored<A>),
    /// Same attestor, but the thing it rests on moved.
    BasisChanged(Stored<A>),
    /// The library calls this `DifferentQuestion` and says it is a caller bug. For a recipe
    /// that gets edited it is the normal "the text changed since" case.
    Edited(Stored<A>),
    /// The row would not even parse as this answer type.
    Unreadable(String),
}

fn check<Q: Question, A>(row: Result<Option<Stored<A>>, String>, attestor: &Reader<Q, A>, question: &Q) -> Check<Q, A> {
    match row {
        Err(e) => Check::Unreadable(e),
        Ok(None) => Check::Missing,
        Ok(Some(stored)) => match stored.into_current(attestor, question) {
            Ok(d) => Check::Current(d),
            Err(Rejection::AttestorChanged(s)) => Check::Stale(*s),
            Err(Rejection::BasisChanged { stored, .. }) => Check::BasisChanged(*stored),
            Err(Rejection::DifferentQuestion(s)) => Check::Edited(*s),
        },
    }
}

impl<Q: Question, A> Check<Q, A> {
    fn is_current(&self) -> bool {
        matches!(self, Check::Current(_))
    }
    fn label(&self) -> &'static str {
        match self {
            Check::Missing => "missing",
            Check::Current(_) => "current",
            Check::Stale(_) => "stale",
            Check::BasisChanged(_) => "basis-changed",
            Check::Edited(_) => "edited",
            Check::Unreadable(_) => "unreadable",
        }
    }
}

/// A human row can be by any labeller. The row does not say which, and an `Attestor`
/// needs the labeller to be built, so I read it back out of my own registry.
fn human_check(db: &Db, r: &Recipe) -> Check<RecipeText, Tag> {
    let stored = match db.get::<Tag>(&r.id, Slot::Human) {
        Err(e) => return Check::Unreadable(e),
        Ok(None) => return Check::Missing,
        Ok(Some(s)) => s,
    };
    let labeller = db
        .deciders
        .get(&stored.attestor().to_string())
        .and_then(|v| v.get("labeller"))
        .and_then(|v| v.as_str());
    let Some(labeller) = labeller else {
        return Check::Unreadable("human attestor id not in my registry".into());
    };
    let d = human_veg(labeller);
    check(Ok(Some(stored)), &d, &r.text)
}

fn diff_identity(old: Option<&Value>, new: &Identity) -> String {
    let new = serde_json::to_value(new).expect("identity");
    let Some(old) = old else { return "old answerer not in registry".into() };
    let (Some(o), Some(n)) = (old.as_object(), new.as_object()) else { return "?".into() };
    let mut out = vec![];
    for (k, nv) in n {
        if o.get(k) != Some(nv) {
            out.push(format!("{k} changed"));
        }
    }
    out.join(", ")
}

// ---------------------------------------------------------------- the staleness report and the refresh

struct Report {
    reask_model: Vec<(String, String)>, // (recipe id, why)
    recompute_calories: Vec<(String, String)>,
    overridden: Vec<String>, // model row not current but a current human label stands
    review_again: Vec<String>, // human label exists but the recipe was edited after it
}

fn plan(db: &Db, recipes: &[Recipe], tagger: &Tagger, calories: &Reader<CalorieQuestion, u64>) -> Report {
    let mut rep = Report { reask_model: vec![], recompute_calories: vec![], overridden: vec![], review_again: vec![] };
    for r in recipes {
        let human = human_check(db, r);
        if matches!(human, Check::Edited(_)) {
            rep.review_again.push(r.id.clone());
        }
        let model = check(db.get::<Tag>(&r.id, Slot::Model), &tagger.attestor, &r.text);
        let why = match &model {
            Check::Current(_) => None,
            Check::Stale(s) => Some(format!(
                "attestor changed ({})",
                diff_identity(db.deciders.get(&s.attestor().to_string()), tagger.attestor.identity())
            )),
            Check::Unreadable(e) => Some(format!("unreadable: {e}")),
            other => Some(other.label().to_string()),
        };
        if let Some(why) = why {
            if human.is_current() {
                rep.overridden.push(r.id.clone());
            } else {
                rep.reask_model.push((r.id.clone(), why));
            }
        }

        let q = CalorieQuestion::of(r);
        let cal = check(db.get::<u64>(&r.id, Slot::Calories), calories, &q);
        match &cal {
            Check::Current(_) => {}
            Check::Stale(s) => rep.recompute_calories.push((
                r.id.clone(),
                format!(
                    "function changed ({})",
                    diff_identity(db.deciders.get(&s.attestor().to_string()), calories.identity())
                ),
            )),
            other => rep.recompute_calories.push((r.id.clone(), other.label().to_string())),
        }
    }
    rep
}

fn refresh(
    db: &mut Db,
    recipes: &[Recipe],
    rep: &Report,
    tagger: &Tagger,
    llm: &StubLlm,
    calories: &Function<CalorieQuestion, u64>,
) {
    for (id, _) in &rep.reask_model {
        let r = recipes.iter().find(|r| &r.id == id).expect("recipe");
        match tagger.ask(llm, r) {
            Ok(d) => db.put(id, Slot::Model, &d, tagger.attestor.identity()),
            // An outage records nothing: the old (stale) row, if any, stays and the
            // question stays open for the next plan().
            Err(e) => println!("  {id}: {e}"),
        }
    }
    for (id, _) in &rep.recompute_calories {
        let r = recipes.iter().find(|r| &r.id == id).expect("recipe");
        let d = calories.ask(&CalorieQuestion::of(r)).expect("calories never has an outage");
        db.put(id, Slot::Calories, &d, calories.identity());
    }
}

fn correct(db: &mut Db, r: &Recipe, labeller: &str, tag: Tag) {
    let d = human_veg(labeller);
    let attestation = d.record(&r.text, Answer::Given(tag)).expect("a tag is always recordable");
    db.put(&r.id, Slot::Human, &attestation, d.identity());
}

fn show(rep: &Report) {
    println!("  re-ask model : {:?}", rep.reask_model);
    println!("  recompute kcal: {:?}", rep.recompute_calories);
    println!("  stale but overridden by a current human label: {:?}", rep.overridden);
    println!("  human label predates an edit, needs another look: {:?}", rep.review_again);
}

/// What the app would show: human if current, else current model, else nothing.
fn effective(db: &Db, r: &Recipe, tagger: &Tagger) -> String {
    if let Check::Current(d) = human_check(db, r) {
        return format!("{:?} (human)", d.answer());
    }
    match check(db.get::<Tag>(&r.id, Slot::Model), &tagger.attestor, &r.text) {
        Check::Current(d) => format!("{:?} (model)", d.answer()),
        other => format!("no current tag ({})", other.label()),
    }
}

fn main() {
    let mut recipes = vec![
        Recipe::new("r1", "Lentil soup", &[("Lentils", 200), ("Onion", 100), ("Carrot", 100)], "Simmer 30 min."),
        Recipe::new("r2", "Beef stew", &[("Beef", 400), ("Potato", 300), ("Carrot", 100)], "Braise 3 h."),
        Recipe::new("r3", "Pad thai", &[("Rice  Noodles", 200), ("Fish sauce", 30), ("Egg", 100), ("Tofu", 100)], "Stir fry."),
        Recipe::new("r4", "Caesar salad", &[("Lettuce", 200), ("Anchovies", 20), ("Parmesan", 30), ("Bread", 60)], "Toss."),
        Recipe::new("r5", "Mystery casserole", &[("casserole mix", 500)], "Bake."),
    ];
    let llm = StubLlm { calls: Cell::new(0) };
    let mut db = Db::default();

    let tagger_v1 = Tagger::new(PROMPT_V1);
    let cal_v1 = calories("1");

    println!("== 1. first pass, nothing stored");
    let rep = plan(&db, &recipes, &tagger_v1, &cal_v1);
    show(&rep);
    refresh(&mut db, &recipes, &rep, &tagger_v1, &llm, &cal_v1);
    println!("  llm calls so far: {}", llm.calls.get());

    println!("== 2. a human corrects Pad thai");
    correct(&mut db, &recipes[2], "reviewer-7", Tag::NotVegetarian);
    for r in &recipes {
        println!("  {:<18} {}", r.text.title, effective(&db, r, &tagger_v1));
    }

    println!("== 3. write to JSON text and read it back into a fresh Db");
    let text = db.to_json();
    println!("  {} bytes; sample row:\n{}", text.len(), serde_json::to_string_pretty(&db.rows["r1/model"]).unwrap());
    let mut db = Db::from_json(&text);

    println!("== 4. prompt changes (v1 -> v2): what is stale?");
    let tagger_v2 = Tagger::new(PROMPT_V2);
    let before = llm.calls.get();
    let rep = plan(&db, &recipes, &tagger_v2, &cal_v1);
    show(&rep);
    refresh(&mut db, &recipes, &rep, &tagger_v2, &llm, &cal_v1);
    println!("  llm calls made by this refresh: {}", llm.calls.get() - before);
    for r in &recipes {
        println!("  {:<18} {}", r.text.title, effective(&db, r, &tagger_v2));
    }

    println!("== 5. nothing changed: plan is empty, zero calls");
    let before = llm.calls.get();
    let rep = plan(&db, &recipes, &tagger_v2, &cal_v1);
    show(&rep);
    refresh(&mut db, &recipes, &rep, &tagger_v2, &llm, &cal_v1);
    println!("  llm calls: {}", llm.calls.get() - before);

    println!("== 6. a typo fix in Lentil soup steps and in Pad thai steps");
    recipes[0] = Recipe::new("r1", "Lentil soup", &[("Lentils", 200), ("Onion", 100), ("Carrot", 100)], "Simmer 35 min.");
    recipes[2] = Recipe::new("r3", "Pad thai", &[("Rice Noodles", 200), ("Fish sauce", 30), ("Egg", 100), ("Tofu", 100)], "Stir fry hot.");
    let before = llm.calls.get();
    let rep = plan(&db, &recipes, &tagger_v2, &cal_v1);
    show(&rep);
    refresh(&mut db, &recipes, &rep, &tagger_v2, &llm, &cal_v1);
    println!("  llm calls: {}  (kcal untouched: calorie question ignores steps)", llm.calls.get() - before);
    for r in &recipes {
        println!("  {:<18} {}", r.text.title, effective(&db, r, &tagger_v2));
    }

    println!("== 7. calorie code bumped to version 2: only kcal is stale");
    let cal_v2 = calories("2");
    let before = llm.calls.get();
    let rep = plan(&db, &recipes, &tagger_v2, &cal_v2);
    show(&rep);
    refresh(&mut db, &recipes, &rep, &tagger_v2, &llm, &cal_v2);
    println!("  llm calls: {}", llm.calls.get() - before);

    println!("== 8. an outage records nothing and the question stays open");
    recipes.push(Recipe::new("r6", "RecordFailed pie", &[("Flour", 300), ("Butter", 150)], "Bake."));
    for round in 1..=2 {
        let before = llm.calls.get();
        let rep = plan(&db, &recipes, &tagger_v2, &cal_v2);
        refresh(&mut db, &recipes, &rep, &tagger_v2, &llm, &cal_v2);
        println!("  round {round}: re-asked {:?}, llm calls {}", rep.reask_model.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), llm.calls.get() - before);
    }

    println!("== 9. gaps, shown rather than described");
    gaps(&mut db, &recipes, &tagger_v2);
}

/// A question that holds the lines as a set where repeats mean something: the set drops the repeat
/// when it is built, so the function and the id both see one line.
#[derive(Question)]
#[question(kind = "recipes.bag-via-set.v1", output = ())]
struct BagViaSet {
    lines: std::collections::BTreeSet<(String, u64)>,
}

#[derive(Question)]
#[question(kind = "recipes.bag-via-counts.v1", output = ())]
struct BagViaBag {
    lines: std::collections::BTreeMap<String, u64>,
}

fn gaps(db: &mut Db, recipes: &[Recipe], tagger: &Tagger) {
    // (a) a human row, same recipe, read through the MODEL decider.
    let r = &recipes[1]; // beef stew, never edited
    correct(db, r, "reviewer-7", Tag::NotVegetarian);
    let mut mixed = Db::default();
    mixed.rows.insert("r2/model".into(), db.rows["r2/human"].clone());
    let v = check(mixed.get::<Tag>("r2", Slot::Model), &tagger.attestor, &r.text);
    println!("  (a) human row through model attestor -> {} (same question, so only the answerer differs)", v.label());

    // (b) a calories row (a number) read as if it were a tag: the answer shape differs.
    let mut wrong = Db::default();
    wrong.rows.insert("r2/model".into(), db.rows["r2/calories"].clone());
    let v = check(wrong.get::<Tag>("r2", Slot::Model), &tagger.attestor, &r.text);
    println!("  (b) row whose answer shape no longer parses -> {}", v.label());

    // (c) Encoder::set and repeated lines.
    let (one_line, two_lines) = (BagViaSet { lines: [("flour".to_string(), 100)].into() }, BagViaSet { lines: [("flour".to_string(), 100), ("flour".to_string(), 100)].into_iter().collect() });
    println!("  (c) one flour line == two identical flour lines collected into a BTreeSet: {} (and a function reads {} line either way)", attest::QuestionId::from_question(&one_line) == attest::QuestionId::from_question(&two_lines), two_lines.lines.len());
    let bag = |n: u64| attest::QuestionId::from_question(&BagViaBag { lines: [("flour".to_string(), 100 * n)].into() });
    println!("  (c') the same as a counted set (the count is in the question): {}", bag(1) == bag(2));

    // (d) a row from a newer writer.
    let newer: Result<Stored<Tag>, _> = serde_json::from_str(r#"{"format":"attest/3"}"#);
    println!("  (d) newer format -> {}", newer.err().map(|e| e.to_string()).unwrap_or_default());
}
