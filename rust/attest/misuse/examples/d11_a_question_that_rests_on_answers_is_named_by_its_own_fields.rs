// EXPECT: RUNTIME
// MISUSE: a later stage holds an answer to a question that itself rests on an answer and on state (`Rules`). Building `Rules` to say what the answer is about would need the rules answer and the day; `Rules::named(txn)` names it by the
//   fields that are part of it. And what `Rules` rests on is NOT on the later stage's basis (holding the whole `Rules` in a plain field would put it there, and move the stage when the day moved).
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "d.txn.v1", output = ())] struct Txn(String);
#[derive(Question)] #[question(kind = "d.rules.v1", output = bool)] struct Rules { txn: Txn, #[question(state)] day: Versioned<()> }
#[derive(Question)] #[question(kind = "d.score.v1", output = bool)] struct Score { txn: Txn, #[question(upstream, about = Rules::named(self.txn.clone()))] rules: Attestation<Rules, bool> }
fn main() {
    let r: Attestor<Rules, bool> = Attestor::service(crate_name!(), "rules", "1").unwrap();
    let rule = |t: &str, day: &str| r.record(&Rules { txn: Txn(t.into()), day: Versioned::new("day", day, ()).unwrap() }, Answer::Given(true)).unwrap();
    let (mine, other) = (rule("a", "2026-10-03"), rule("b", "2026-10-03"));
    let ok = QuestionId::from_question(&Score { txn: Txn("a".into()), rules: mine.clone() }).is_ok();
    let wrong = QuestionId::from_question(&Score { txn: Txn("a".into()), rules: other }).is_err();
    let basis = prepare_basis(&Score { txn: Txn("a".into()), rules: mine });
    if ok && wrong && basis == (1, 0) { runtime("named by its fields: its own rules are accepted, another txn's refused, and the day is not on the basis") } else { silent("wrong-answer", &format!("{ok} {wrong} {basis:?}")) }
}
fn prepare_basis(s: &Score) -> (usize, usize) { let a: Attestor<Score, bool> = Attestor::service(crate_name!(), "score", "1").unwrap(); let m = a.record(s, Answer::Given(true)).unwrap(); (m.basis().upstreams().len(), m.basis().states().len()) }
