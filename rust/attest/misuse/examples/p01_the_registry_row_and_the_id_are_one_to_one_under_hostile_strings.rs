// EXPECT: RUNTIME
// MISUSE: (weight audit pressure test.) There is no kind list now, only one rule over (kind label, crate_name, name, parts), so the
//   promise that matters is that the registry row (what `Reader::identity` serializes) and the id are one-to-one: two different
//   rows must never share an id (a stale row would read as current), and one row must never have two ids. 40000 random
//   identities from all five constructors, strings built from the separators the preimage and the row use (`:`, `param:`,
//   `part:0`, newlines, quotes, empty-looking text), and the flat row must never repeat a key (a repeated key would let JSON
//   readers keep either value).
use misuse::*;
use std::collections::HashMap;

struct Pairs(Vec<(String, String)>);
impl<'de> Deserialize<'de> for Pairs {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Pairs;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a flat map of strings") }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, mut m: M) -> Result<Pairs, M::Error> {
                let mut v = vec![];
                while let Some((k, x)) = m.next_entry::<String, String>()? { v.push((k, x)); }
                Ok(Pairs(v))
            }
        }
        d.deserialize_map(V)
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str { xs[(self.next() % xs.len() as u64) as usize] }
}

const IDENT: &[&str] = &["a", "b", "ab", "a:b", "param:a", "part:0", "name", "version", "kind", "labeller", "x y", "é", "\"q\"", "1"];
const TEXT: &[&str] = &["p", "pa", "p\nparam:a\nq", "p\n", "{\"enum\":[]}", "a:b", "version", "g1", "g1\n", "kind", "é"];

fn fn_a(_: &Word) -> Answer<u64> { Answer::Given(1) }

fn main() {
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let mut by_row: HashMap<Vec<(String, String)>, AttestorId> = HashMap::new();
    let mut by_id: HashMap<AttestorId, Vec<(String, String)>> = HashMap::new();
    let (mut built, mut refused) = (0, 0);
    for _ in 0..40000 {
        let which = rng.next() % 4;
        let ids: Vec<(String, String)>;
        let id: AttestorId;
        let r: Result<(AttestorId, String), IdentityError> = match which {
            0 => Function::<Word, u64>::new(crate_name!(), "n", rng.pick(IDENT), fn_a).map(|f| (*f.id(), serde_json::to_string(f.identity()).unwrap())).or_else(|e| Err(e)),
            1 => Attestor::<Word, u64>::service(crate_name!(), "n", rng.pick(IDENT)).map(|f| (*f.id(), serde_json::to_string(f.identity()).unwrap())),
            2 => Attestor::<Word, u64>::human(crate_name!(), rng.pick(IDENT), rng.pick(TEXT)).map(|f| (*f.id(), serde_json::to_string(f.identity()).unwrap())),
            _ => {
                let (k1, v1, k2, v2) = (rng.pick(IDENT), rng.pick(TEXT), rng.pick(IDENT), rng.pick(IDENT));
                let parameters: Vec<(&str, &str)> = if rng.next() % 2 == 0 { vec![(k1, v1)] } else { vec![(k1, v1), (k2, v2)] };
                Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: rng.pick(IDENT), prompt: "p", schema: "s", prompt_digest: "d", parameters: &parameters })
                    .map(|f| (*f.id(), serde_json::to_string(f.identity()).unwrap()))
            }
        };
        let (i, json) = match r { Ok(x) => x, Err(_) => { refused += 1; continue; } };
        id = i;
        built += 1;
        let Pairs(row) = serde_json::from_str(&json).unwrap();
        let keys: std::collections::HashSet<&String> = row.iter().map(|(k, _)| k).collect();
        if keys.len() != row.len() { return silent("poison", &format!("a registry row repeats a key: {json}")); }
        ids = row;
        if let Some(prev) = by_row.insert(ids.clone(), id) { if prev != id { return silent("wrong-answer", &format!("one row, two ids: {ids:?}")); } }
        if let Some(prev) = by_id.insert(id, ids.clone()) { if prev != ids { return silent("wrong-answer", &format!("two rows share {id}: {prev:?} vs {ids:?}")); } }
    }
    println!("built {built}, refused {refused}, distinct rows {}", by_row.len());
    runtime("registry row and id are one-to-one over every identity built");
}
