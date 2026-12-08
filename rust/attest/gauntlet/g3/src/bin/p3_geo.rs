// Geocoding addresses through a vendor API at a version; dispatcher pins; county lookup against a boundary table.
#[path = "../db.rs"]
mod db;
use attest::{crate_name, Answer, Attestation, Attestor, Encode, Function, Question, QuestionId, CrateName, Rejection, Stored, Versioned};
use db::{Db, Lookup};
use serde::{Deserialize, Serialize};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::BTreeMap;

const CRATE: CrateName = crate_name!();

#[derive(Question)]
#[question(kind = "geo.raw.v1", output = Addr)]
struct Raw(String);

// What the vendor reads is the NORMALISED address, so that is the question; spellings that normalise alike share one vendor call.
#[derive(Question, Serialize, Deserialize, Clone, PartialEq, Debug)]
#[question(kind = "geo.addr.v1", output = Geo)]
struct Addr { number: String, street: String, city: String, region: String }

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)]
enum Quality { Rooftop, Interpolated, Centroid }

// Floats are not encodable in a question, and a vendor's jitter would be a new answer, so: integers, microdegrees.
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)]
struct Geo { lat_e6: i64, lon_e6: i64, quality: Quality }

#[derive(Question)]
#[question(kind = "geo.located.v1", output = Geo)]
struct Located {
    addr: Addr,
    #[question(upstream, about = self.addr)]
    vendor: Attestation<Addr, Geo>,
    #[question(upstream, about = self.addr)]
    pin: Option<Attestation<Addr, Geo>>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Copy)]
struct Cell { lat_e4: i64, lon_e4: i64 }

#[derive(Question)]
#[question(kind = "geo.cell.v1", output = Cell)]
struct CellQ { addr: Addr, #[question(upstream, about = Located::named(self.addr.clone()))] at: Attestation<Located, Geo> }

#[derive(Encode, Serialize, Deserialize, Clone)]
struct Zone { name: String, lat_lo: i64, lat_hi: i64 }

#[derive(Question)]
#[question(kind = "geo.county.v1", output = String)]
struct CountyQ {
    addr: Addr,
    #[question(upstream, about = CellQ::named(self.addr.clone()))]
    cell: Attestation<CellQ, Cell>,
    #[question(state)]
    zones: Versioned<Vec<Zone>>,
}

fn normalise(raw: &str, rev: u8) -> Answer<Addr> {
    let lower = raw.to_lowercase().replace(['.', ','], " ");
    let w: Vec<&str> = lower.split_whitespace().collect();
    if w.len() < 4 { return Answer::Declined { detail: "too short".into() }; }
    let exp = |s: &str| match s { "st" => "street".to_string(), "ave" if rev >= 2 => "avenue".to_string(), o => o.to_string() };
    Answer::Given(Addr { number: w[0].into(), street: w[1..w.len() - 2].iter().map(|s| exp(s)).collect::<Vec<_>>().join(" "), city: w[w.len() - 2].into(), region: w[w.len() - 1].into() })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let norm1 = Function::new(CRATE, "normalise-address", "1", |r: &Raw| normalise(&r.0, 1))?;
    let norm2 = Function::new(CRATE, "normalise-address", "2", |r: &Raw| normalise(&r.0, 2))?;
    let located_fn = Function::new(CRATE, "pin-beats-vendor", "1", |q: &Located| match q.pin.as_ref().and_then(|p| p.given()).or(q.vendor.given()) {
        Some(g) => Answer::Given(*g), None => Answer::Declined { detail: "no location".into() } })?;
    let cell_fn = Function::new(CRATE, "snap-to-cell", "1", |q: &CellQ| match q.at.given() {
        Some(g) => Answer::Given(Cell { lat_e4: g.lat_e6.div_euclid(100), lon_e4: g.lon_e6.div_euclid(100) }), None => Answer::Declined { detail: "no point".into() } })?;
    let county_fn = Function::new(CRATE, "county-of-cell", "1", |q: &CountyQ| match q.cell.given() {
        Some(c) => q.zones.value().iter().find(|z| (z.lat_lo..z.lat_hi).contains(&c.lat_e4)).map(|z| Answer::Given(z.name.clone())).unwrap_or(Answer::Declined { detail: "outside every zone".into() }),
        None => Answer::Declined { detail: "no cell".into() } })?;
    let dispatcher: Attestor<Addr, Geo> = Attestor::human(CRATE, "dispatcher:9", "pin-rules-2026")?;

    // stub vendor: (version) -> lookup; v3.3 jitters by 1 microdegree on odd numbers and finally covers 99 Elm
    let calls = StdCell::new(0u32);
    let down = StdCell::new(false);
    let vendor_stub = |ver: &str, a: &Addr| -> Result<Option<Geo>, std::io::Error> {
        if down.get() { return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "vendor 503")); }
        calls.set(calls.get() + 1);
        let n: i64 = a.number.parse().unwrap_or(0);
        if n == 99 && ver == "v3.2" { return Ok(None); }
        let jitter = if ver == "v3.3" && n % 2 == 1 { 1 } else { 0 };
        Ok(Some(Geo { lat_e6: 40_000_000 + n * 10_000 + jitter, lon_e6: -75_000_000 - n * 3_000, quality: Quality::Rooftop }))
    };
    let mut db = Db::default();
    let zones = |label: &'static str, split: i64| Versioned::new("zones", label, vec![Zone { name: "north".into(), lat_lo: 400_000, lat_hi: split }, Zone { name: "south".into(), lat_lo: split, lat_hi: 500_000 }]);

    let raws = ["123 Main St., Springfield, IL", "123 main street springfield il", "17 Oak Ave Springfield IL", "99 Elm St Springfield IL", "123 MAIN ST SPRINGFIELD IL"];
    let ref_calls = &calls;
    let report = RefCell::new(Vec::<String>::new());

    let mut round = |label: &str, norm: &Function<Raw, Addr>, ver: &'static str, zl: Versioned<Vec<Zone>>, pins: &[(&Addr, &Attestation<Addr, Geo>)], db: &mut Db| -> Result<(), Box<dyn std::error::Error>> {
        let vendor: Attestor<Addr, Geo> = Attestor::service(CRATE, "geocoder", ver)?;
        let before = ref_calls.get();
        let (mut renorm, mut located, mut cells, mut counties, mut miss_geo) = (0, 0, 0, 0, 0);
        let mut out = vec![];
        for r in raws {
            let rq = Raw(r.into());
            let addr_a = match db.get(norm, &rq) { Lookup::Current(a) => a, _ => { renorm += 1; let a = norm.ask(&rq)?; db.put(&a); a } };
            let Some(addr) = addr_a.given().cloned() else { continue };
            let vend = match db.get(&vendor, &addr) {
                Lookup::Current(a) => Some(a),
                _ => match vendor_stub(ver, &addr) {
                    Ok(Some(g)) => Some(vendor.record(&addr, Answer::Given(g))?),
                    Ok(None) => Some(vendor.record(&addr, Answer::Declined { detail: "no match".into() })?),
                    Err(e) => { out.push(format!("{r}: {e}: left open")); None }
                } };
            let Some(vend) = vend else { continue };
            db.put(&vend);
            let pin = pins.iter().find(|(a, _)| **a == addr).map(|(_, p)| (*p).clone());
            let lq = Located { addr: addr.clone(), vendor: vend, pin };
            let loc = match db.get(&located_fn, &lq) { Lookup::Current(a) => a, _ => { located += 1; let a = located_fn.ask(&lq)?; db.put(&a); a } };
            let cq = CellQ { addr: addr.clone(), at: loc };
            let cell = match db.get(&cell_fn, &cq) { Lookup::Current(a) => a, _ => { cells += 1; let a = cell_fn.ask(&cq)?; db.put(&a); a } };
            let kq = CountyQ { addr: addr.clone(), cell, zones: zl.clone() };
            let county = match db.get(&county_fn, &kq) { Lookup::Current(a) => a, _ => { counties += 1; let a = county_fn.ask(&kq)?; db.put(&a); a } };
            out.push(format!("{r} -> {:?}", county.given().map(|s| s.as_str()).unwrap_or("(none)")));
            miss_geo += kq.cell.given().is_none() as u32;
        }
        println!("{label}: vendor calls {}, renormalised {renorm}, located {located}, cells {cells}, counties {counties}, no-location {miss_geo}", ref_calls.get() - before);
        report.borrow_mut().extend(out);
        Ok(())
    };

    round("first", &norm1, "v3.2", zones("z1", 400_500)?, &[], &mut db)?;
    round("again", &norm1, "v3.2", zones("z1", 400_500)?, &[], &mut db)?;
    round("normaliser v2 (same outputs on this corpus)", &norm2, "v3.2", zones("z1", 400_500)?, &[], &mut db)?;
    round("vendor v3.3 (jitter 1 microdegree, 99 Elm now covered)", &norm2, "v3.3", zones("z1", 400_500)?, &[], &mut db)?;
    round("zone table moved", &norm2, "v3.3", zones("z2", 400_900)?, &[], &mut db)?;
    round("zone label bumped, same contents", &norm2, "v3.3", zones("z3", 400_900)?, &[], &mut db)?;

    let addr17 = match normalise("17 Oak Ave Springfield IL", 2) { Answer::Given(a) => a, _ => unreachable!() };
    let pin = dispatcher.record(&addr17, Answer::Given(Geo { lat_e6: 40_300_000, lon_e6: -75_050_000, quality: Quality::Rooftop }))?;
    db.put(&pin);
    round("dispatcher pins 17 Oak", &norm2, "v3.3", zones("z3", 400_900)?, &[(&addr17, &pin)], &mut db)?;
    round("vendor v3.4 with pin standing", &norm2, "v3.4", zones("z3", 400_900)?, &[(&addr17, &pin)], &mut db)?;
    down.set(true);
    round("vendor v3.5 outage", &norm2, "v3.5", zones("z3", 400_900)?, &[(&addr17, &pin)], &mut db)?;
    down.set(false);
    // read the previous vendor row for a display-while-refreshing
    let v34: Attestor<Addr, Geo> = Attestor::service(CRATE, "geocoder", "v3.4")?;
    let v35: Attestor<Addr, Geo> = Attestor::service(CRATE, "geocoder", "v3.5")?;
    let key = format!("{}/{}", attest::QuestionId::from_question(&addr17)?, v34.id());
    let old: Stored<Geo> = serde_json::from_str(&db.0[&key])?;
    match old.into_current(&v35, &addr17) { Err(Rejection::AttestorChanged(o)) => println!("previous answer while refreshing: {:?}", o.unverified()), _ => println!("?") }
    println!("{}", report.borrow().iter().rev().take(5).cloned().collect::<Vec<_>>().join("\n"));
    let _ = BTreeMap::<u8, u8>::new();
    // THE HOLE (gauntlet bug B): 123 Main's location resting on the vendor's answer for 17 Oak, and a county of 99 Elm's cell resting on 17 Oak's
    let vendor: Attestor<Addr, Geo> = Attestor::service(CRATE, "geocoder", "v3.4")?;
    let main_st = match normalise("123 main street springfield il", 2) { Answer::Given(a) => a, _ => unreachable!() };
    let oak_geo = vendor.record(&addr17, Answer::Given(Geo { lat_e6: 40_170_000, lon_e6: -75_051_000, quality: Quality::Rooftop }))?;
    let swapped = Located { addr: main_st.clone(), vendor: oak_geo.clone(), pin: None };
    match located_fn.ask(&swapped) {
        Ok(a) => println!("123 Main located from 17 Oak's vendor answer: ACCEPTED {:?}", a.given()),
        Err(e) => println!("123 Main located from 17 Oak's vendor answer: REFUSED: {e}"),
    }
    let oak_loc = located_fn.ask(&Located { addr: addr17.clone(), vendor: oak_geo, pin: None })?;
    let oak_cell = cell_fn.ask(&CellQ { addr: addr17.clone(), at: oak_loc })?;
    println!("123 Main's county from 17 Oak's cell: {}", match QuestionId::from_question(&CountyQ { addr: main_st, cell: oak_cell, zones: zones("z3", 400_900)? }) { Ok(_) => "ACCEPTED".to_string(), Err(e) => format!("REFUSED, no id: {e}") });
    Ok(())
}
