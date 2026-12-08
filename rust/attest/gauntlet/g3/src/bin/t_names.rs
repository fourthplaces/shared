use attest::{origin, Answer, Attestor, Function, Input, Origin};
const ORIGIN: Origin = origin!();
#[derive(Input)] #[input(kind = "t.q.v1")] struct Q(String);
fn main() {
    let show = |l: &str, r: Result<String, String>| println!("{l}: {}", match r { Ok(s) => format!("accepted {s}"), Err(e) => format!("refused: {e}") });
    show("service empty version", Attestor::<Q, u8>::service(ORIGIN, "n", "").map(|a| a.id().to_string()).map_err(|e| e.to_string()));
    show("service empty name", Attestor::<Q, u8>::service(ORIGIN, "", "1").map(|a| a.id().to_string()).map_err(|e| e.to_string()));
    show("human empty guidelines", Attestor::<Q, u8>::human(ORIGIN, "bob", "").map(|a| a.id().to_string()).map_err(|e| e.to_string()));
    show("human empty labeller", Attestor::<Q, u8>::human(ORIGIN, "", "g").map(|a| a.id().to_string()).map_err(|e| e.to_string()));
    show("function version == name swap", Function::new(ORIGIN, "1", "word-count", |_: &Q| Answer::Given(1u8)).map(|a| a.id().to_string()).map_err(|e| e.to_string()));
    show("service name with spaces/case", Attestor::<Q, u8>::service(ORIGIN, "Geo Coder", "V3.2 ").map(|a| a.id().to_string()).map_err(|e| e.to_string()));
    let a = Attestor::<Q, u8>::service(ORIGIN, "geocoder", "v3.2").unwrap();
    let _ = a;
    let h1 = Attestor::<Q, u8>::human(ORIGIN, "Recruiter:7", "g").unwrap();
    let h2 = Attestor::<Q, u8>::human(ORIGIN, "recruiter:7", "g").unwrap();
    println!("labeller case same id: {}", h1.id() == h2.id());
    // a service and a function with same name+version: same id?
    let f = Function::new(ORIGIN, "x", "1", |_: &Q| Answer::Given(1u8)).unwrap();
    let s = Attestor::<Q, u8>::service(ORIGIN, "x", "1").unwrap();
    println!("function vs service same name/version same id: {}", f.id() == s.id());
    println!("{}", serde_json::to_string(&s.identity()).unwrap());
    println!("{}", serde_json::to_string(&Attestor::<Q, u8>::human(ORIGIN, "bob", "g").unwrap().identity()).unwrap());
}
