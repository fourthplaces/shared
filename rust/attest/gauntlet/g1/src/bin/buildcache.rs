//! A build cache for compiler outputs.
use attest::{origin, Answer, Attestation, Attestor, Encode, Function, Input, InputId, Model, Origin, Rejection, Stored, Upstream, Versioned};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;

const ORIGIN: Origin = origin!();

fn fnv(bytes: &[u8]) -> u64 { let mut h = 0xcbf29ce484222325u64; for b in bytes { h ^= *b as u64; h = h.wrapping_mul(0x100000001b3); } h }

#[derive(Encode, Clone, Debug)]
enum Target { X86_64, Aarch64 }

// model: suggests flags for a unit. Its answer is a list of flags.
#[derive(Input, Clone)]
#[input(kind = "g1.build.unit.v1")]
struct Unit { path: String, source: String }

#[derive(Input, Clone)]
#[input(kind = "g1.build.compile.v1")]
struct Compile {
    unit: Unit,
    target: Target,
    opt_level: u8,
    #[input(set)]
    defines: Vec<String>,
    #[input(upstream)]
    advice: Attestation<Unit, Vec<String>>,
    #[input(state)]
    headers: Versioned<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Object { hash: u64, bytes: u64 }

#[derive(Input)]
#[input(kind = "g1.build.link.v1")]
struct Link {
    output: String,
    #[input(upstream)]
    objects: Vec<Attestation<Compile, Object>>,
}

// the "early cutoff" variant: link rests on the object hashes via state, not upstream
#[derive(Input)]
#[input(kind = "g1.build.link_by_hash.v1")]
struct LinkByHash {
    output: String,
    #[input(state)]
    objects: Versioned<Vec<u64>>,
}

// A release engineer signs one specific linked binary.
#[derive(Input)]
#[input(kind = "g1.build.sign.v1")]
struct Sign { of_input: InputId, of_answer: attest::AnswerDigest, #[input(upstream)] binary: Upstream<Link, Object> }

fn advisor(epoch: &'static str) -> Attestor<Unit, Vec<String>> {
    Attestor::model(ORIGIN, Model { name: "flag-advisor", model: "code-lm-2026-04-01", prompt: "Suggest compiler flags.", schema: "json-array-of-strings", params: &[("temperature","0"),("epoch",epoch)] }).unwrap()
}
fn compiler(version: &'static str) -> Function<Compile, Object> {
    Function::new(ORIGIN, "cc", version, |c: &Compile| {
        let mut buf = c.unit.source.as_bytes().to_vec();
        buf.extend(format!("{:?}{}{:?}", c.target, c.opt_level, c.defines).bytes());
        for f in c.advice.given().cloned().unwrap_or_default() { buf.extend(f.bytes()); }
        buf.extend(c.headers.value());
        if c.unit.source.contains("#error") { return Answer::NotGiven { detail: "compile error".into() }; }
        Answer::Given(Object { hash: fnv(&buf), bytes: buf.len() as u64 })
    }).unwrap()
}
fn linker() -> Function<Link, Object> {
    Function::new(ORIGIN, "ld", "2.41", |l: &Link| {
        let hs: Vec<u64> = l.objects.iter().filter_map(|o| o.given().map(|o| o.hash)).collect();
        Answer::Given(Object { hash: fnv(&hs.iter().flat_map(|h| h.to_le_bytes()).collect::<Vec<_>>()), bytes: hs.len() as u64 })
    }).unwrap()
}
fn linker_by_hash() -> Function<LinkByHash, Object> {
    Function::new(ORIGIN, "ld-by-hash", "2.41", |l: &LinkByHash| {
        Answer::Given(Object { hash: fnv(&l.objects.value().iter().flat_map(|h| h.to_le_bytes()).collect::<Vec<_>>()), bytes: l.objects.value().len() as u64 })
    }).unwrap()
}

fn status<A: Serialize + serde::de::DeserializeOwned, I: Input>(tag: &str, row: &str, r: &attest::Reader<I, A>, q: &I) {
    let s: Stored<A> = serde_json::from_str(row).unwrap();
    println!("{tag}: {}", match s.into_current(r, q) { Ok(_) => "CURRENT".into(), Err(Rejection::AttestorChanged(_)) => "AttestorChanged".into(), Err(Rejection::BasisChanged{..}) => "BasisChanged".into(), Err(e) => format!("other: {e}") });
}

fn hdr(tag: &str) -> Versioned<[u8; 32]> { let mut h = [0u8; 32]; h[..tag.len()].copy_from_slice(tag.as_bytes()); Versioned::new("sysroot-headers", "glibc-2.39", h).unwrap() }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let adv = advisor("1");
    let units: Vec<Unit> = (0..3).map(|i| Unit { path: format!("src/m{i}.c"), source: format!("int f{i}(void){{return {i};}}\n/* comment */") }).collect();
    let mut advice = vec![];
    for u in &units { advice.push(adv.record(u, Answer::Given(vec!["-fno-plt".to_string()]))?); }

    let mk = |u: &Unit, a: &Attestation<Unit, Vec<String>>, hd: &str, defs: Vec<&str>| Compile { unit: u.clone(), target: Target::X86_64, opt_level: 2, defines: defs.into_iter().map(String::from).collect(), advice: a.clone(), headers: hdr(hd) };
    let cc1 = compiler("gcc-13.2");
    let mut qs: Vec<Compile> = units.iter().zip(&advice).map(|(u, a)| mk(u, a, "h1", vec!["A", "B"])).collect();
    let objs: Vec<_> = qs.iter().map(|q| cc1.ask(q)).collect::<Result<_, _>>()?;
    let ld = linker();
    let lq = Link { output: "app".into(), objects: objs.clone() };
    let bin = ld.ask(&lq)?;
    let lh = linker_by_hash();
    let lhq = LinkByHash { output: "app".into(), objects: Versioned::new("objects", "build-1", objs.iter().map(|o| o.given().unwrap().hash).collect::<Vec<_>>())? };
    let bin_h = lh.ask(&lhq)?;
    println!("linked: {:?} / by-hash {:?}", bin.given(), bin_h.given());

    // store
    let mut store: BTreeMap<String, String> = BTreeMap::new();
    for o in &objs { store.insert(format!("{}/{}", o.input(), o.attestor()), serde_json::to_string(o)?); }
    let row_link = serde_json::to_string(&bin)?;
    let row_link_h = serde_json::to_string(&bin_h)?;
    let row_obj0 = serde_json::to_string(&objs[0])?;
    std::fs::write(std::env::temp_dir().join("g1_build_store.json"), serde_json::to_string(&store)?)?;
    let store2: BTreeMap<String, String> = serde_json::from_str(&std::fs::read_to_string(std::env::temp_dir().join("g1_build_store.json"))?)?;
    println!("store round trip rows: {}", store2.len());

    println!("--- A. defines reordered ({{B,A}} vs {{A,B}}): should NOT be stale");
    let q0b = mk(&units[0], &advice[0], "h1", vec!["B", "A"]);
    status("obj0", &row_obj0, &cc1, &q0b);
    println!("--- B. compiler bump 13.2 -> 13.3 (same output)");
    let cc2 = compiler("gcc-13.3");
    status("obj0 under new cc", &row_obj0, &cc2, &qs[0]);
    let objs2: Vec<_> = qs.iter().map(|q| cc2.ask(q)).collect::<Result<_, _>>()?;
    let lq2 = Link { output: "app".into(), objects: objs2.clone() };
    status("link after compiler bump, objects identical bytes", &row_link, &ld, &lq2);
    println!("--- C. comment-only edit in m0.c: new source => new question, same object hash?");
    let mut u0 = units[0].clone(); u0.source = u0.source.replace("/* comment */", "/* edited */");
    let adv0 = adv.record(&u0, Answer::Given(vec!["-fno-plt".into()]))?;
    qs[0] = mk(&u0, &adv0, "h1", vec!["A", "B"]);
    let o0 = cc1.ask(&qs[0])?;
    println!("object hash changed? {} (hash includes source so yes: that's my stub; real compiler would strip comments)", o0.given() != objs[0].given());
    println!("--- D. header set changed");
    let qh = mk(&units[1], &advice[1], "h2", vec!["A", "B"]);
    status("obj1 with new headers", &serde_json::to_string(&objs[1])?, &cc1, &qh);
    println!("--- E. model advisor bump with same advice");
    let adv2 = advisor("2");
    let advice2 = adv2.record(&units[2], Answer::Given(vec!["-fno-plt".to_string()]))?;
    let q2e = mk(&units[2], &advice2, "h1", vec!["A", "B"]);
    status("obj2 after advisor bump, same flags", &serde_json::to_string(&objs[2])?, &cc1, &q2e);
    let advice2b = adv2.record(&units[2], Answer::Given(vec!["-fplt".to_string()]))?;
    let q2f = mk(&units[2], &advice2b, "h1", vec!["A", "B"]);
    status("obj2 after advisor bump, different flags", &serde_json::to_string(&objs[2])?, &cc1, &q2f);
    println!("--- F. link by upstream vs by hash when ONE object is rebuilt to identical bytes by new compiler");
    let lhq2 = LinkByHash { output: "app".into(), objects: Versioned::new("objects", "build-2", objs2.iter().map(|o| o.given().unwrap().hash).collect::<Vec<_>>())? };
    status("link-by-hash, label moved build-1 -> build-2 with same values", &row_link_h, &lh, &lhq2);
    println!("--- G. link object order");
    let mut rev = objs.clone(); rev.reverse();
    status("link with objects reversed", &row_link, &ld, &Link { output: "app".into(), objects: rev });
    println!("--- H. signing");
    let signer: Attestor<Sign, String> = Attestor::human(ORIGIN, "release-eng:dan", "release-policy-3")?;
    let sq = Sign { of_input: *bin.input(), of_answer: *bin.answer_digest(), binary: bin.other_question() };
    let sig = signer.record(&sq, Answer::Given("approved".into()))?;
    let row_sig = serde_json::to_string(&sig)?;
    status("signature, nothing moved", &row_sig, &signer, &sq);
    // relink after a real source change -> different binary
    let lq3 = Link { output: "app".into(), objects: vec![o0.clone(), objs[1].clone(), objs[2].clone()] };
    let bin3 = ld.ask(&lq3)?;
    let sq3 = Sign { of_input: *bin3.input(), of_answer: *bin3.answer_digest(), binary: bin3.other_question() };
    println!("signature question id for new binary equals old? {} (Link id has no objects in it: {})", InputId::of(&sq) == InputId::of(&sq3), InputId::of(&lq) == InputId::of(&lq3));
    status("old signature vs new binary's sign question", &row_sig, &signer, &sq3);

    println!("--- I. failures are answers");
    let bad = Unit { path: "bad.c".into(), source: "#error nope".into() };
    let adv_bad = adv.record(&bad, Answer::Given(vec![]))?;
    let qb = mk(&bad, &adv_bad, "h1", vec![]);
    println!("bad compile -> {:?}", cc1.ask(&qb)?.answer());
    println!("--- J. scale: 2000 units of 20KB each");
    let big: Vec<Unit> = (0..2000).map(|i| Unit { path: format!("src/u{i}.c"), source: format!("{}{i}", "x".repeat(20_000)) }).collect();
    let t = Instant::now();
    let mut n = 0u64;
    for u in &big {
        let a = adv.record(u, Answer::Given(vec![]))?;
        let c = mk(u, &a, "h1", vec![]);
        let o = cc1.ask(&c)?;
        let row = serde_json::to_string(&o)?;
        let s: Stored<Object> = serde_json::from_str(&row)?;
        if s.into_current(&cc1, &c).is_ok() { n += 1; }
    }
    println!("{n} units asked+stored+checked in {:?} (debug build)", t.elapsed());
    cutoff()?;
    Ok(())
}

// The real build-system test: edit a comment; the compiler (which strips comments) emits the same object.
fn strip(src: &str) -> String { src.lines().filter(|l| !l.trim_start().starts_with("/*")).collect::<Vec<_>>().join("\n") }
fn cutoff() -> Result<(), Box<dyn std::error::Error>> {
    println!("--- K. early cutoff across an edited source (comment-only edit, object bytes identical)");
    let cc = Function::new(ORIGIN, "cc-strip", "1", |c: &Compile| {
        let b = strip(&c.unit.source);
        Answer::Given(Object { hash: fnv(b.as_bytes()), bytes: b.len() as u64 })
    })?;
    let adv = advisor("1");
    let u = Unit { path: "a.c".into(), source: "int f(){return 1;}\n/* old comment */".into() };
    let u2 = Unit { path: "a.c".into(), source: "int f(){return 1;}\n/* new comment */".into() };
    let a = adv.record(&u, Answer::Given(vec![]))?;
    let a2 = adv.record(&u2, Answer::Given(vec![]))?;
    let mk = |u: &Unit, a: &Attestation<Unit, Vec<String>>| Compile { unit: u.clone(), target: Target::X86_64, opt_level: 2, defines: vec![], advice: a.clone(), headers: hdr("h1") };
    let (q, q2) = (mk(&u, &a), mk(&u2, &a2));
    let (o, o2) = (cc.ask(&q)?, cc.ask(&q2)?);
    println!("object digests equal: {}; compile question ids equal: {}", o.answer_digest() == o2.answer_digest(), InputId::of(&q) == InputId::of(&q2));
    let ld = linker();
    let l = ld.ask(&Link { output: "app".into(), objects: vec![o.clone()] })?;
    let row = serde_json::to_string(&l)?;
    status("link (upstream = Attestation<Compile,..>) after comment edit", &row, &ld, &Link { output: "app".into(), objects: vec![o2.clone()] });
    // the same thing, but holding the cheap Upstream handle
    #[derive(Input)]
    #[input(kind = "g1.build.link_h.v1")]
    struct LinkH { output: String, #[input(upstream)] objects: Vec<Upstream<Compile, Object>> }
    let ldh: Attestor<LinkH, Object> = Attestor::service(ORIGIN, "ld-handle", "1")?;
    let lh = ldh.record(&LinkH { output: "app".into(), objects: vec![o.other_question()] }, Answer::Given(Object { hash: 1, bytes: 1 }))?;
    status("link (upstream = Upstream handle) after comment edit", &serde_json::to_string(&lh)?, &ldh, &LinkH { output: "app".into(), objects: vec![o2.other_question()] });
    Ok(())
}
