use attest::{origin, Answer, Attestor, Function, Input, Model, Origin, Versioned, InputId};
const ORIGIN: Origin = origin!();
#[derive(Input)]
#[input(kind = "probe.q.v1")]
struct Q { x: u64 }
fn m(prompt: &'static str, params: &'static [(&'static str, &'static str)]) -> Result<Attestor<Q, u64>, attest::IdentityError> {
    Attestor::model(ORIGIN, Model { name: "m", model: "m-1", prompt, schema: "text", params })
}
fn main() {
    println!("empty prompt: {:?}", m("", &[]).err().map(|e| e.to_string()));
    println!("empty param value: {:?}", m("p", &[("t", "")]).err().map(|e| e.to_string()));
    println!("duplicate param key: {:?}", m("p", &[("t", "1"), ("t", "2")]).err().map(|e| e.to_string()));
    println!("param order irrelevant? {}", m("p", &[("a", "1"), ("b", "2")]).unwrap().id() == m("p", &[("b", "2"), ("a", "1")]).unwrap().id());
    println!("trailing newline in prompt moves id? {}", m("p", &[]).unwrap().id() != m("p\n", &[]).unwrap().id());
    println!("temperature 0 vs 0.0 moves id? {}", m("p", &[("t", "0")]).unwrap().id() != m("p", &[("t", "0.0")]).unwrap().id());
    println!("empty fn version: {:?}", Function::new(ORIGIN, "f", "", |_: &Q| Answer::Given(1u64)).err().map(|e| e.to_string()));
    println!("empty fn name: {:?}", Function::new(ORIGIN, "", "1", |_: &Q| Answer::Given(1u64)).err().map(|e| e.to_string()));
    println!("human empty labeller: {:?}", Attestor::<Q, u64>::human(ORIGIN, "", "g").err().map(|e| e.to_string()));
    println!("human/service same strings same id? {}", Attestor::<Q, u64>::human(ORIGIN, "x", "1").unwrap().id() == Attestor::<Q, u64>::service(ORIGIN, "x", "1").unwrap().id());
    println!("swapped human args (guidelines,labeller) compile & differ: {}", Attestor::<Q, u64>::human(ORIGIN, "g1", "alice").unwrap().id() != Attestor::<Q, u64>::human(ORIGIN, "alice", "g1").unwrap().id());
    println!("versioned empty label: {:?}", Versioned::new("t", "", 1u64).err().map(|e| e.to_string()));
    println!("Q{{x:5}} id stable text: {}", InputId::of(&Q { x: 5 }));
    // Option<Option>, f32 answer
    let a: Attestor<Q, Option<Option<u64>>> = Attestor::service(ORIGIN, "oo", "1").unwrap();
    println!("Some(None) answer: {:?}", a.record(&Q { x: 1 }, Answer::Given(Some(None))).err().map(|e| e.to_string()));
    let f: Attestor<Q, f32> = Attestor::service(ORIGIN, "f32", "1").unwrap();
    println!("f32 0.1 answer: {:?}", f.record(&Q { x: 1 }, Answer::Given(0.1f32)).map(|_| "ok").map_err(|e| e.to_string()));
    let h: Attestor<Q, std::collections::HashSet<String>> = Attestor::service(ORIGIN, "hs", "1").unwrap();
    let hs: std::collections::HashSet<String> = ["a", "b", "c", "d", "e"].iter().map(|s| s.to_string()).collect();
    println!("HashSet answer: {:?}", h.record(&Q { x: 1 }, Answer::Given(hs)).map(|_| "ok").map_err(|e| e.to_string()));
    let v: Attestor<Q, serde_json::Value> = Attestor::service(ORIGIN, "v", "1").unwrap();
    println!("serde_json::Value answer: {:?}", v.record(&Q { x: 1 }, Answer::Given(serde_json::json!({"a": 1}))).map(|_| "ok").map_err(|e| e.to_string()));
}
