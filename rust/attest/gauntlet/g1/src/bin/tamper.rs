use attest::*;
use serde_json::Value;
#[derive(Input, Clone)] #[input(kind = "g1.tamper.q.v1")] struct Item(String);
#[derive(Input, Clone)] #[input(kind = "g1.tamper.r.v1")] struct Rev { item: Item, #[input(upstream)] pre: Upstream<Item, String>, #[input(state)] guide: Versioned<&'static str> }
fn g(t: &'static str) -> Versioned<&'static str> { Versioned::new("guide", "v", t).unwrap() }
fn chk(tag: &str, v: &Value, r: &Reader<Rev, String>, q: &Rev) {
    match serde_json::from_value::<Stored<String>>(v.clone()) {
        Err(e) => println!("{tag}: read error: {e}"),
        Ok(s) => println!("{tag}: {}", match s.into_current(r, q) { Ok(_) => "CURRENT".to_string(), Err(e) => format!("rejected: {e}") }),
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model: Attestor<Item, String> = Attestor::service(origin!(), "pre", "1")?;
    let human: Attestor<Rev, String> = Attestor::human(origin!(), "ana", "g1")?;
    let it = Item("x".into());
    let pre = model.record(&it, Answer::Given("cat".into()))?;
    let q_old = Rev { item: it.clone(), pre: pre.same_question(&it)?, guide: g("old guide") };
    let row = human.record(&q_old, Answer::Given("cat".into()))?;
    let v: Value = serde_json::to_value(&row)?;
    println!("{}", serde_json::to_string(&v)?);
    chk("untouched", &v, &human, &q_old);
    // today's question after the guide text changed
    let q_new = Rev { item: it.clone(), pre: pre.same_question(&it)?, guide: g("new guide") };
    chk("guide edited (honest)", &v, &human, &q_new);
    // 1. edit the answer
    let mut t = v.clone(); t["answer"]["given"] = "dog".into();
    chk("answer edited in row", &t, &human, &q_old);
    // 2. edit the answer AND digest? digest format unknown to an outsider; try dropping the digest
    let mut t = v.clone(); t.as_object_mut().unwrap().remove("answer_digest");
    chk("digest removed", &t, &human, &q_old);
    // 3. forge the basis: copy the basis of today's question's row
    let fresh = human.record(&q_new, Answer::Given("cat".into()))?;
    let fv: Value = serde_json::to_value(&fresh)?;
    let mut t = v.clone(); t["basis"] = fv["basis"].clone();
    chk("basis overwritten with today's basis (stale answer, forged currency)", &t, &human, &q_new);
    // 4. forge the attestor id
    let model_now: Attestor<Rev, String> = Attestor::human(origin!(), "ana", "g2")?;
    let mut t = v.clone(); t["attestor"] = serde_json::to_value(model_now.id())?;
    chk("attestor id overwritten with the NEW guidelines' id", &t, &model_now, &q_old);
    // 5. unknown format
    let mut t = v.clone(); t["format"] = "attest/2".into();
    chk("format attest/2", &t, &human, &q_old);
    // 6. extra unknown field
    let mut t = v.clone(); t["note"] = "analyst comment".into();
    chk("extra field 'note' added by my DB", &t, &human, &q_old);
    Ok(())
}
