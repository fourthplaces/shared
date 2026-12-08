use attest::{origin, Answer, AnswerDigest, Attestation, Attestor, AttestorId, Encode, Function, Input, InputId, Model, Origin, Reader, Stored, Upstream, Versioned};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;

const ORIGIN: Origin = origin!();

#[derive(Default, Serialize, Deserialize)]
struct Store(BTreeMap<String, String>);
impl Store {
    fn put<I: Input, A: Serialize>(&mut self, a: &Attestation<I, A>) {
        self.0.insert(format!("{}/{}", a.input(), a.attestor()), serde_json::to_string(a).unwrap());
    }
    fn current<I: Input, A: Serialize + DeserializeOwned>(&self, r: &Reader<I, A>, q: &I) -> bool {
        let Some(json) = self.0.get(&format!("{}/{}", InputId::of(q), r.id())) else { return false };
        match serde_json::from_str::<Stored<A>>(json).unwrap().into_current(r, q) {
            Ok(_) => true,
            Err(why) => { println!("      [{}]", why.to_string().chars().take(90).collect::<String>()); false }
        }
    }
}

#[derive(Encode, Clone)]
struct Raster { w: u32, h: u32, px: Vec<u8> }
fn raster(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> Raster {
    Raster { w, h, px: (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| f(x, y)).collect() }
}

// ---- questions ----
#[derive(Input)]
#[input(kind = "g7.sat.change.v1")]
struct Change {
    region: String,
    before: Raster,
    after: Raster,
    threshold: u64, // a function's setting is a field of the question
    #[input(state)]
    calibration: Versioned<[u8; 32]>,
}
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
struct Diff { changed_milli: u64, mean_delta: f64 }

#[derive(Input)]
#[input(kind = "g7.sat.classify.v1")]
struct Classify { region: String, #[input(upstream)] diff: Attestation<Change, Diff> }
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
enum Label { Construction, Flood, Cloud, NoChange }

// analyst rules on the model's label for this region
#[derive(Input)]
#[input(kind = "g7.sat.confirm.v1")]
struct Confirm { region: String, #[input(upstream)] target: Upstream<Classify, Label> }
// the README's "exact answer" pattern, for comparison
#[derive(Input)]
#[input(kind = "g7.sat.confirm_exact.v1")]
struct ConfirmExact { region: String, of_input: InputId, of_attestor: AttestorId, of_answer: AnswerDigest, #[input(upstream)] target: Upstream<Classify, Label> }
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
enum Verdict { Confirmed, Rejected, Relabel(Label) }

#[derive(Input)]
#[input(kind = "g7.sat.alert.v1")]
struct Alert {
    region: String,
    #[input(upstream)] label: Attestation<Classify, Label>,
    #[input(upstream)] analyst: Option<Attestation<Confirm, Verdict>>,
}
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
enum Level { Page, Ticket, Ignore }

// ---- attestors ----
fn diff_fn(v: &str) -> Function<Change, Diff> {
    Function::new(ORIGIN, "pixel-diff", v, |q: &Change| {
        let n = q.before.px.len();
        if q.before.w != q.after.w || q.before.h != q.after.h { return Answer::NotGiven { detail: "size mismatch".into() }; }
        let (mut hit, mut sum) = (0u64, 0u64);
        for (a, b) in q.before.px.iter().zip(&q.after.px) { let d = a.abs_diff(*b) as u64; sum += d; if d > q.threshold { hit += 1; } }
        Answer::Given(Diff { changed_milli: hit * 1000 / (n as u64).max(1), mean_delta: sum as f64 / n as f64 })
    }).unwrap()
}
const VISION: &str = "Given the change statistics, label the change.";
fn classifier(snapshot: &str) -> Attestor<Classify, Label> {
    Attestor::model(ORIGIN, Model { name: "change-classifier", model: snapshot, prompt: VISION, schema: r#"{"enum":["Construction","Flood","Cloud","NoChange"]}"#, params: &[("temperature", "0")] }).unwrap()
}
fn stub_classify(d: &Diff, flip: bool) -> Label {
    match (d.changed_milli, flip) { (0..=20, _) => Label::NoChange, (_, true) => Label::Flood, (21..=400, _) => Label::Construction, _ => Label::Cloud }
}
fn policy() -> Function<Alert, Level> {
    Function::new(ORIGIN, "alert-policy", "1", |q: &Alert| {
        let label = match q.analyst.as_ref().and_then(|a| a.given()) {
            Some(Verdict::Rejected) => return Answer::Given(Level::Ignore),
            Some(Verdict::Relabel(l)) => l.clone(),
            _ => match q.label.given() { Some(l) => l.clone(), None => return Answer::NotGiven { detail: "no label".into() } },
        };
        Answer::Given(match label { Label::Flood => Level::Page, Label::Construction => Level::Ticket, _ => Level::Ignore })
    }).unwrap()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut st = Store::default();
    let before = raster(64, 64, |x, y| ((x + y) % 200) as u8);
    let after = raster(64, 64, |x, y| if x < 32 && y < 32 { 250 } else { ((x + y) % 200) as u8 }); // a quarter changed
    let cal = |c: u8| Versioned::new("sensor-calibration", format!("c{c}"), [c; 32]).unwrap();
    let cq = |thr: u64, c: u8| Change { region: "delta-7".into(), before: before.clone(), after: after.clone(), threshold: thr, calibration: cal(c) };

    let t = Instant::now();
    let big = raster(1024, 1024, |x, _| x as u8);
    let _ = InputId::of(&Change { region: "big".into(), before: big.clone(), after: big, threshold: 5, calibration: cal(1) });
    println!("encode two 1 MiB rasters into an id: {:?}", t.elapsed());

    let (df, cls, pol) = (diff_fn("1"), classifier("stub-vision-2026-03-01"), policy());
    let d = df.ask(&cq(10, 1))?;
    println!("diff: {:?}", d.given());
    let cq1 = |d: &Attestation<Change, Diff>| Classify { region: "delta-7".into(), diff: d.clone() };
    let lab = cls.record(&cq1(&d), Answer::Given(stub_classify(d.given().unwrap(), false)))?;
    println!("label: {:?}", lab.given());
    let analyst: Attestor<Confirm, Verdict> = Attestor::human(ORIGIN, "lee", "imagery-sop-4")?;
    let analyst_x: Attestor<ConfirmExact, Verdict> = Attestor::human(ORIGIN, "lee", "imagery-sop-4")?;
    let cfq = |l: &Attestation<Classify, Label>| Confirm { region: "delta-7".into(), target: l.other_question() };
    let cfx = |l: &Attestation<Classify, Label>| ConfirmExact { region: "delta-7".into(), of_input: *l.input(), of_attestor: *l.attestor(), of_answer: *l.answer_digest(), target: l.other_question() };
    let conf = analyst.record(&cfq(&lab), Answer::Given(Verdict::Relabel(Label::Flood)))?;
    let confx = analyst_x.record(&cfx(&lab), Answer::Given(Verdict::Confirmed))?;
    let alq = |l: &Attestation<Classify, Label>, c: Option<&Attestation<Confirm, Verdict>>| Alert { region: "delta-7".into(), label: l.clone(), analyst: c.cloned() };
    let a_model = pol.ask(&alq(&lab, None))?;
    let a_human = pol.ask(&alq(&lab, Some(&conf)))?;
    println!("alert model-only={:?} with analyst={:?}", a_model.given(), a_human.given());
    st.put(&d); st.put(&lab); st.put(&conf); st.put(&confx); st.put(&a_model); st.put(&a_human);

    // 1. threshold is part of the question
    println!("1. threshold 10->11 same id? {}", InputId::of(&cq(10, 1)) == InputId::of(&cq(11, 1)));
    // 2. calibration revised, but the numbers it produces are the same -> diff stale, everything below via early cutoff?
    println!("2. calibration c2: diff current={}", st.current(&df, &cq(10, 2)));
    let d2 = df.ask(&cq(10, 2))?;
    println!("   same words from diff? {}  classify row current={}  analyst current={}", d2.answer_digest() == d.answer_digest(),
        st.current(&cls, &cq1(&d2)), st.current(&analyst, &cfq(&lab)));
    // 3. diff function bumped to v2 (a refactor, same numbers)
    let d3 = diff_fn("2").ask(&cq(10, 1))?;
    println!("3. diff v2 same numbers: classify current={}", st.current(&cls, &cq1(&d3)));
    // 4. new classifier snapshot, same label: analyst + alert current?
    let cls2 = classifier("stub-vision-2026-09-01");
    let lab2 = cls2.record(&cq1(&d), Answer::Given(stub_classify(d.given().unwrap(), false)))?;
    println!("4. classifier snapshot bumped, same label: analyst current={} analyst(exact pattern) current={} alert current={}",
        st.current(&analyst, &cfq(&lab2)), st.current(&analyst_x, &cfx(&lab2)), st.current(&pol, &alq(&lab2, Some(&conf))));
    // 5. classifier changes its mind
    let lab3 = cls2.record(&cq1(&d), Answer::Given(stub_classify(d.given().unwrap(), true)))?;
    println!("5. classifier says {:?}: analyst current={} alert current={}", lab3.given(), st.current(&analyst, &cfq(&lab3)), st.current(&pol, &alq(&lab3, Some(&conf))));
    // 6. analyst arrives (None -> Some)
    let mut st6 = Store::default(); st6.put(&a_model);
    println!("6. alert row stored without analyst; asked WITH analyst: current={}  (same key as the with-analyst row? {})", st6.current(&pol, &alq(&lab, Some(&conf))), a_model.input() == a_human.input() && a_model.attestor() == a_human.attestor());
    // 7. analyst guidelines bumped
    let analyst2: Attestor<Confirm, Verdict> = Attestor::human(ORIGIN, "lee", "imagery-sop-5")?;
    println!("7. guidelines bumped: analyst current={}", st.current(&analyst2, &cfq(&lab)));
    // 8. degenerate raster: mean of nothing
    let empty = Raster { w: 0, h: 0, px: vec![] };
    let r = df.ask(&Change { region: "x".into(), before: empty.clone(), after: empty, threshold: 1, calibration: cal(1) });
    println!("8. empty raster: {}", match &r { Ok(a) => format!("{:?}", a.answer()), Err(e) => format!("Err permanent={} {}", e.is_permanent(), e) });
    // 8b. -0.0 mean
    #[derive(Serialize, Deserialize, PartialEq, Debug)] struct Z(f64);
    let zf: Function<Raster2, Z> = Function::new(ORIGIN, "zero", "1", |_: &Raster2| Answer::Given(Z(-0.0)))?;
    println!("8b. -0.0 answer ok? {}", zf.ask(&Raster2 { n: 1 }).is_ok());
    // 9. answer enum variant renamed without bumping anything: read error, not stale
    let row = serde_json::to_string(&lab)?.replace("Construction", "Building");
    println!("9. variant renamed in stored row (digest now wrong): {:?}", serde_json::from_str::<Stored<Label>>(&row).map(|_| ()).map_err(|e| e.to_string().chars().take(50).collect::<String>()));
    #[derive(Serialize, Deserialize, PartialEq, Debug, Clone)] enum Label2 { Build, Flood, Cloud, NoChange }
    let c2: Attestor<Classify, Label2> = Attestor::model(ORIGIN, Model { name: "change-classifier", model: "stub-vision-2026-03-01", prompt: VISION, schema: r#"{"enum":["Construction","Flood","Cloud","NoChange"]}"#, params: &[("temperature", "0")] })?;
    println!("   same identity, answer type with renamed variant: same attestor id as the old one? {}", c2.id() == cls.id());
    println!("   old row read as Label2: {:?}", serde_json::from_str::<Stored<Label2>>(&serde_json::to_string(&lab)?).map(|s| s.into_current(&c2, &cq1(&d)).is_ok()).map_err(|e| e.to_string().chars().take(50).collect::<String>()));
    // 10. JSON file round trip
    std::fs::write("satellite_store.json", serde_json::to_string_pretty(&st)?)?;
    let back: Store = serde_json::from_str(&std::fs::read_to_string("satellite_store.json")?)?;
    println!("10. reloaded: alert(with analyst) current={}", back.current(&pol, &alq(&lab, Some(&conf))));
    Ok(())
}
#[derive(Input)] #[input(kind = "g7.sat.zero.v1")] struct Raster2 { n: u64 }
