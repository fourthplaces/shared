use attest::{origin, Answer, Attestor, Input, Origin, Stored};
const ORIGIN: Origin = origin!();
#[derive(Input)] #[input(kind = "t.q.v1")] struct Q(String);
fn main() {
    let m: Attestor<Q, String> = Attestor::service(ORIGIN, "m", "1").unwrap();
    let q = Q("x".into());
    let j = serde_json::to_string(&m.record(&q, Answer::Given("hi".to_string())).unwrap()).unwrap();
    let t = |l: &str, j: String| println!("{l}: {}", match serde_json::from_str::<Stored<String>>(&j) { Err(e) => format!("unreadable: {e}"), Ok(s) => match s.into_current(&m, &q) { Ok(_) => "current".into(), Err(w) => format!("rejected: {w}") } });
    t("as written", j.clone());
    t("format attest/9", j.replace("attest/1", "attest/9"));
    t("extra top-level field", j.replacen('{', "{\"note\":\"hand edited\",", 1));
    t("answer given->not_given", j.replace("{\"given\":\"hi\"}", "{\"not_given\":{\"detail\":\"\"}}"));
    t("basis dropped", j.replace("\"basis\":{\"upstream\":[],\"state\":[]},", ""));
    t("input id edited", j.replacen("in1:", "in1:0", 1));
    t("attestor id swapped to another", j.replacen("at1:", "at1:f", 1));
    // answer_digest recomputed for a different answer = a determined writer, nothing signs the row
    let other = serde_json::to_string(&m.record(&q, Answer::Given("pwn".to_string())).unwrap()).unwrap();
    t("another draw's row at this key (consistent forgery of a draw)", other);
    let wrong_q = Q("y".into());
    let s: Stored<String> = serde_json::from_str(&j).unwrap();
    println!("row read for another question: {}", match s.into_current(&m, &wrong_q) { Ok(_) => "CURRENT".into(), Err(w) => format!("{w}") });
}
