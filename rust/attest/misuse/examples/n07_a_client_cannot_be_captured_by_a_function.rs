// EXPECT: COMPILER E0308
// ERR: expected fn pointer
// MISUSE: a model the library "can run" through a blocking client held in a closure: a function pointer cannot capture the client, so there is no honest way to make the library run a model.
use misuse::*;
struct Client;
impl Client { fn complete(&self, _: &str) -> String { "yes".into() } }
fn main() {
    let client = Client;
    let _ = Function::new(crate_name!(), "triage", "1", |w: &Word| Answer::Given(client.complete(&w.0)));
}
