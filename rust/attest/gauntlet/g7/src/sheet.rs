use attest::{origin, Answer, Attestation, Attestor, Function, Input, InputId, Model, Origin, Reader, Stored, Versioned};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;

const ORIGIN: Origin = origin!();

#[derive(Default, Serialize, Deserialize)]
struct Store(BTreeMap<String, String>);
impl Store {
    fn put<I: Input, A: Serialize>(&mut self, a: &Attestation<I, A>) {
        self.0.insert(format!("{}/{}", a.input(), a.attestor()), serde_json::to_string(a).unwrap());
    }
    fn current<I: Input, A: Serialize + DeserializeOwned>(&self, r: &Reader<I, A>, q: &I) -> Option<Attestation<I, A>> {
        let json = self.0.get(&format!("{}/{}", InputId::of(q), r.id()))?;
        serde_json::from_str::<Stored<A>>(json).ok()?.into_current(r, q).ok()
    }
}

#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
enum Val { Num(i64), Err(String) }

// A cell's value rests on the *effective* values of its references (pin or computed).
#[derive(Input)]
#[input(kind = "g7.sheet.cell.v1")]
struct Cell {
    sheet: String, addr: String, formula: String, dep_addrs: Vec<String>,
    #[input(upstream)] deps: Vec<Attestation<Effective, Val>>,
    #[input(state)] rates: Versioned<Vec<(String, Option<u64>)>>, // only the rows this formula reads
    #[input(state)] day: Versioned<Option<String>>,               // only cells that call TODAY()
}
#[derive(Input)]
#[input(kind = "g7.sheet.pin.v1")]
struct Pinned { sheet: String, addr: String, edit: u64 }
#[derive(Input)]
#[input(kind = "g7.sheet.effective.v1")]
struct Effective {
    sheet: String, addr: String,
    #[input(upstream)] computed: Attestation<Cell, Val>,
    #[input(upstream)] pin: Option<Attestation<Pinned, Val>>,
}
#[derive(Input)]
#[input(kind = "g7.sheet.explain.v1")]
struct Explain { sheet: String, addr: String, formula: String, #[input(upstream)] value: Attestation<Effective, Val> }

// ---- evaluator: expr := term (('+'|'-') term)*, term := atom ('*' atom)*, atom := int | REF | MAX(e,e) | FX(CCY) | TODAY() ----
struct P<'a> { s: &'a [u8], i: usize, q: &'a Cell }
impl P<'_> {
    fn peek(&self) -> u8 { *self.s.get(self.i).unwrap_or(&0) }
    fn word(&mut self) -> String { let st = self.i; while self.peek().is_ascii_alphanumeric() { self.i += 1 } String::from_utf8_lossy(&self.s[st..self.i]).into() }
    fn expr(&mut self) -> Result<i64, String> {
        let mut v = self.term()?;
        while matches!(self.peek(), b'+' | b'-') { let op = self.peek(); self.i += 1; let r = self.term()?; v = if op == b'+' { v + r } else { v - r } }
        Ok(v)
    }
    fn term(&mut self) -> Result<i64, String> {
        let mut v = self.atom()?;
        while matches!(self.peek(), b'*' | b'/') {
            let op = self.peek(); self.i += 1; let r = self.atom()?;
            v = if op == b'*' { v * r } else if r == 0 { return Err("#DIV/0!".into()) } else { v / r }
        }
        Ok(v)
    }
    fn atom(&mut self) -> Result<i64, String> {
        let w = self.word();
        if w.is_empty() { return Err("#PARSE".into()) }
        if let Ok(n) = w.parse::<i64>() { return Ok(n) }
        if self.peek() == b'(' {
            self.i += 1;
            let r = match w.as_str() {
                "MAX" => { let a = self.expr()?; self.i += 1; let b = self.expr()?; a.max(b) }
                "FX" => { let c = self.word(); match self.q.rates.value().iter().find(|(k, _)| *k == c) { Some((_, Some(r))) => *r as i64, _ => return Err("#NAME".into()) } }
                "TODAY" => self.q.day.value().as_ref().and_then(|d| d.replace('-', "").parse().ok()).ok_or("#NA")?,
                _ => return Err("#NAME".into()),
            };
            self.i += 1; // ')'
            return Ok(r);
        }
        let k = self.q.dep_addrs.iter().position(|a| *a == w).ok_or("#REF")?;
        match self.q.deps[k].given() { Some(Val::Num(n)) => Ok(*n), Some(Val::Err(e)) => Err(e.clone()), None => Err("#DEP".into()) }
    }
}
fn eval_fn(v: &str) -> Function<Cell, Val> {
    Function::new(ORIGIN, "sheet-eval", v, |q: &Cell| {
        let mut p = P { s: q.formula.as_bytes(), i: 0, q };
        Answer::Given(match p.expr() { Ok(n) if p.i == q.formula.len() => Val::Num(n), Ok(_) => Val::Err("#PARSE".into()), Err(e) => Val::Err(e) })
    }).unwrap()
}
fn effective_fn() -> Function<Effective, Val> {
    Function::new(ORIGIN, "pin-wins", "1", |q: &Effective| match (q.pin.as_ref().and_then(|p| p.given()), q.computed.given()) {
        (Some(p), _) => Answer::Given(p.clone()),
        (None, Some(c)) => Answer::Given(c.clone()),
        (None, None) => Answer::NotGiven { detail: "no value".into() },
    }).unwrap()
}
const EXPLAIN_V1: &str = "Explain this spreadsheet formula in a sentence.";
const EXPLAIN_V2: &str = "In one plain sentence, what does this formula compute?";
fn explainer(p: &'static str) -> Attestor<Explain, String> {
    Attestor::model(ORIGIN, Model { name: "explainer", model: "stub-exp-2026-04-01", prompt: p, schema: "text", params: &[] }).unwrap()
}

// ---- engine ----
struct Sheet { formulas: BTreeMap<String, String>, pins: BTreeMap<String, (u64, i64)>, fx: BTreeMap<String, u64>, day: Option<String>, fx_label: String }
struct Fns { eval: Function<Cell, Val>, eff: Function<Effective, Val>, pinner: Attestor<Pinned, Val>, exp: Attestor<Explain, String> }
#[derive(Default)]
struct Engine { store: Store, asks: usize }
fn norm(f: &str) -> String { f.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase() }
fn refs(f: &str) -> (Vec<String>, Vec<String>, bool) {
    let (mut deps, mut ccys) = (vec![], vec![]);
    let b = f.as_bytes(); let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphabetic() {
            let st = i; while i < b.len() && b[i].is_ascii_alphanumeric() { i += 1 }
            let w = &f[st..i];
            if b.get(i) == Some(&b'(') { if w == "FX" { let e = f[i..].find(')').unwrap() + i; ccys.push(f[i + 1..e].to_string()); i = e } }
            else if w.ends_with(|c: char| c.is_ascii_digit()) && !deps.contains(&w.to_string()) { deps.push(w.to_string()) }
        } else { i += 1 }
    }
    ccys.sort();
    (deps, ccys, f.contains("TODAY("))
}
impl Engine {
    fn get<I: Input, A: Serialize + DeserializeOwned + PartialEq>(&mut self, who: &Function<I, A>, q: &I) -> Attestation<I, A> {
        if let Some(a) = self.store.current(who, q) { return a }
        self.asks += 1;
        let a = who.ask(q).unwrap();
        self.store.put(&a);
        a
    }
    fn cell(&mut self, f: &Fns, sh: &Sheet, addr: &str, stack: &mut Vec<String>) -> Result<(Attestation<Effective, Val>, String), String> {
        if stack.iter().any(|s| s == addr) { return Err(format!("cycle through {addr}")) }
        let formula = norm(sh.formulas.get(addr).ok_or(format!("{addr} is empty"))?);
        stack.push(addr.to_string());
        let (dep_addrs, ccys, today) = refs(&formula);
        let mut deps = vec![];
        for d in &dep_addrs { deps.push(self.cell(f, sh, d, stack)?.0) }
        stack.pop();
        let rates = ccys.iter().map(|c| (c.clone(), sh.fx.get(c).copied())).collect::<Vec<_>>();
        let cq = Cell { sheet: "s1".into(), addr: addr.into(), formula: formula.clone(), dep_addrs, deps,
            rates: Versioned::new("rates", sh.fx_label.clone(), rates).unwrap(),
            day: Versioned::new("day", "d", if today { sh.day.clone() } else { None }).unwrap() };
        let computed = self.get(&f.eval, &cq);
        let pin = sh.pins.get(addr).map(|(edit, v)| {
            let pq = Pinned { sheet: "s1".into(), addr: addr.into(), edit: *edit };
            self.store.current(&f.pinner, &pq).unwrap_or_else(|| { let a = f.pinner.record(&pq, Answer::Given(Val::Num(*v))).unwrap(); self.store.put(&a); a })
        });
        Ok((self.get(&f.eff, &Effective { sheet: "s1".into(), addr: addr.into(), computed, pin }), formula))
    }
    // recalculates every cell; returns how many answers had to be (re)made
    fn recalc(&mut self, f: &Fns, sh: &Sheet) -> (usize, BTreeMap<String, Result<Val, String>>) {
        let before = self.asks;
        let mut out = BTreeMap::new();
        for a in sh.formulas.keys() {
            out.insert(a.clone(), self.cell(f, sh, a, &mut vec![]).map(|(e, _)| e.given().cloned().unwrap_or(Val::Err("none".into()))));
        }
        (self.asks - before, out)
    }
    fn explain(&mut self, f: &Fns, sh: &Sheet, addr: &str, model: &Attestor<Explain, String>) -> usize {
        let (eff, formula) = self.cell(f, sh, addr, &mut vec![]).unwrap();
        let q = Explain { sheet: "s1".into(), addr: addr.into(), formula: formula.clone(), value: eff };
        if self.store.current(model, &q).is_some() { return 0 }
        let a = model.record(&q, Answer::Given(format!("{addr} computes {formula}"))).unwrap();
        self.store.put(&a);
        1
    }
}

fn sheet(rows: &[(&str, &str)]) -> Sheet {
    Sheet { formulas: rows.iter().map(|(a, f)| (a.to_string(), f.to_string())).collect(), pins: BTreeMap::new(),
        fx: [("EUR".to_string(), 1_100_000u64), ("GBP".to_string(), 1_300_000)].into(), day: Some("2026-10-04".into()), fx_label: "ecb-1".into() }
}
fn fns(eval_v: &str, exp: &'static str) -> Fns {
    Fns { eval: eval_fn(eval_v), eff: effective_fn(), pinner: Attestor::human(ORIGIN, "craig", "pin-guide-1").unwrap(), exp: explainer(exp) }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let f = fns("1", EXPLAIN_V1);
    let mut e = Engine::default();
    let mut sh = sheet(&[("A1", "5"), ("B1", "7"), ("C1", "A1 + B1"), ("D1", "MAX(C1, 100)"), ("E1", "D1*2"), ("F1", "fx(EUR)*A1"), ("G1", "TODAY()"), ("H1", "A1/0"), ("I1", "H1+1"), ("Z9", "1000")]);
    let (n, vals) = e.recalc(&f, &sh);
    println!("first recalc: {n} answers made (10 cells x 2 rows each = 20 expected); C1={:?} D1={:?} F1={:?} G1={:?} I1={:?}", vals["C1"], vals["D1"], vals["F1"], vals["G1"], vals["I1"]);
    println!("2. recalc again: {} answers", e.recalc(&f, &sh).0);
    sh.formulas.insert("C1".into(), "a1+  b1".into());
    println!("3. C1 respelled `a1+  b1`: {} answers", e.recalc(&f, &sh).0);
    sh.formulas.insert("A1".into(), "6".into());
    let (n, v) = e.recalc(&f, &sh);
    println!("4. A1 5->6: {n} answers; D1 still {:?} (MAX clamps -> early cutoff should spare E1)", v["D1"]);
    sh.formulas.insert("Y9".into(), "1".into());
    println!("5. unrelated new cell Y9: {} answers (expect 2)", e.recalc(&f, &sh).0);
    sh.fx.insert("GBP".into(), 1_350_000);
    println!("6. GBP rate changed (label unchanged), nobody reads GBP: {} answers", e.recalc(&f, &sh).0);
    sh.fx.insert("EUR".into(), 1_150_000);
    println!("6b. EUR rate changed (label unchanged): {} answers (expect F1 pair = 2)", e.recalc(&f, &sh).0);
    sh.fx_label = "ecb-2".into();
    println!("6c. rate table label bumped, no value changed: {} answers (cells reading rates only: F1)", e.recalc(&f, &sh).0);
    println!("   (and G1/others without rates unaffected? the label sits in every cell's `rates` state)");
    sh.day = Some("2026-10-05".into());
    println!("7. day moved: {} answers (expect G1 only = 2)", e.recalc(&f, &sh).0);
    sh.pins.insert("C1".into(), (1, 500));
    let (n, v) = e.recalc(&f, &sh);
    println!("8. craig pins C1=500: {n} answers; C1={:?} D1={:?}", v["C1"], v["D1"]);
    sh.formulas.insert("B1".into(), "9".into());
    let (n, v) = e.recalc(&f, &sh);
    println!("8b. B1 changed under the pin: {n} answers; C1={:?} (pin must hold) D1={:?}", v["C1"], v["D1"]);
    sh.pins.remove("C1");
    let (n, v) = e.recalc(&f, &sh);
    println!("8c. pin removed: {n} answers; C1={:?}", v["C1"]);
    // explainer
    let x1 = e.explain(&f, &sh, "E1", &f.exp);
    sh.formulas.insert("A1".into(), "7".into());
    let x2 = e.explain(&f, &sh, "E1", &f.exp);
    println!("9. explain E1: first={x1}; after A1 changes but E1's value stays: {x2} (0 = early cutoff)");
    let f2 = fns("1", EXPLAIN_V2);
    println!("   explainer prompt reworded: {} re-asks; recalc cells: {} answers", e.explain(&f2, &sh, "E1", &f2.exp), e.recalc(&f2, &sh).0);
    // function version
    let f3 = fns("2", EXPLAIN_V2);
    println!("10. eval v2 (same behaviour): {} answers (all cells + effective rows)", e.recalc(&f3, &sh).0);
    // cycle
    sh.formulas.insert("P1".into(), "Q1+1".into());
    sh.formulas.insert("Q1".into(), "P1+1".into());
    let (_, v) = e.recalc(&f3, &sh);
    println!("11. cycle: P1={:?}", v["P1"]);
    // persist + cold start
    std::fs::write("sheet_store.json", serde_json::to_string(&e.store)?)?;
    let mut cold = Engine { store: serde_json::from_str(&std::fs::read_to_string("sheet_store.json")?)?, asks: 0 };
    sh.formulas.remove("P1"); sh.formulas.remove("Q1");
    println!("12. cold start from JSON ({} rows): {} answers", cold.store.0.len(), cold.recalc(&f3, &sh).0);
    Ok(())
}
