// EXPECT: RUNTIME
// MISUSE: corrupt rows are refused at deserialize. Every corruption here is ONE field of a row that has an upstream answer and a state in its basis,
//   so each is refused for the reason it names (the break round added `path` to the basis, and the first rows of this case, which had no path, were then
//   refused for lacking it: the blank-role check was no longer tested by anything until the rows were rebuilt from a complete one).
use misuse::*;
#[derive(Question)] #[question(kind = "m.c63.v1", output = u64)]
struct Q { about: String, #[question(upstream, about = Word("u".into()))] up: Attestation<Word, u64>, #[question(state)] st: Versioned<()> }
fn main() {
    let up = draw().record(&Word::new("u"), Answer::Given(1)).unwrap();
    let who: Attestor<Q, u64> = Attestor::service(crate_name!(), "c63", "1").unwrap();
    let q = Q { about: "x".into(), up: up.clone(), st: Versioned::new("rules", "1", ()).unwrap() };
    let good = serde_json::to_value(&who.record(&q, Answer::Given(1)).unwrap()).unwrap();
    assert!(serde_json::from_value::<Stored<u64>>(good.clone()).is_ok(), "the starting row must read");
    let mut bad = Vec::new();
    let top = [("question", json!("nope")), ("question", json!("in1:zz")), ("attestor", json!("at1.human:")), ("attestor", json!("at1.alien:00")), ("answer_digest", json!("an1:00")), ("answer_digest", json!(1)), ("basis", json!(null)), ("format", json!(7)), ("answer", json!({"given": "x"})), ("answer", json!({}))];
    for (k, v) in top { let mut j = good.clone(); j[k] = v; bad.push(j); }
    // one blank or malformed part of the basis at a time
    for (at, key, v) in [("upstream", "path", json!("")), ("upstream", "question", json!("in1:zz")), ("upstream", "answer", json!("an1:zz")), ("state", "path", json!("")), ("state", "name", json!("")), ("state", "version", json!(" ")), ("state", "value", json!("sv1:zz"))] {
        let mut j = good.clone(); j["basis"][at][0][key] = v; bad.push(j);
    }
    for key in ["kind", "crate_name", "name"] { let mut j = good.clone(); j["basis"]["upstream"][0]["role"][key] = json!(" "); bad.push(j); }
    for (at, key) in [("upstream", "path"), ("upstream", "role"), ("state", "path"), ("state", "version")] { let mut j = good.clone(); j["basis"][at][0].as_object_mut().unwrap().remove(key); bad.push(j); }
    for k in ["question", "attestor", "basis", "answer", "answer_digest", "format"] { let mut j = good.clone(); j.as_object_mut().unwrap().remove(k); bad.push(j); }
    let n = bad.len();
    let refused = bad.into_iter().filter(|j| serde_json::from_value::<Stored<u64>>(j.clone()).is_err()).count();
    if refused == n { runtime(&format!("all {n} corrupt rows refused at deserialize")); } else { silent("poison", &format!("{}/{n} corrupt rows accepted", n - refused)); }
}
