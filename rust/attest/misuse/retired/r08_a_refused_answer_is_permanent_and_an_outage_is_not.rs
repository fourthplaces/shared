// RETIRED with the outage half of the old `NoReply` (`new`, `is_permanent`; attest design D2): the library runs no call that can fail for a reason outside the data, so there is no outage to tell from a refusal and no wrapping that could turn one into the other. A crate that calls a model sorts its own call's failures in its own error type.
// EXPECT: RUNTIME
// MISUSE: a retry loop around ask: a pure function that answers NaN gets the same refusal five times, and an outage looks identical (revision 2: one RecordFailed for both,
//   only the text differed, so a loop spun forever). `is_permanent` tells them apart; the loop below stops on the first permanent one.
use misuse::*;
word_of!(f64);
fn nan(_: &Word) -> Answer<f64> { Answer::Given(f64::NAN) }
fn main() {
    let f = Function::new(crate_name!(), "nan", "1", nan).unwrap();
    let mut tries = 0;
    let e = loop {
        tries += 1;
        match f.ask(&Word::new("x")) {
            Err(e) if !e.is_permanent() && tries < 5 => continue,
            Err(e) => break e,
            Ok(_) => unreachable!(),
        }
    };
    let outage = RecordFailed::new("provider down");
    if e.is_permanent() && tries == 1 && !outage.is_permanent() { runtime("stopped after 1 try on a permanent refusal; an outage stays retryable"); } else { silent("design", "the loop spun"); }
}
