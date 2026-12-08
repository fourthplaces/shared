// EXPECT: RUNTIME
// MISUSE: without serde_json's `float_roundtrip`, a tenth or more of ordinary f64 answers parse one ULP off, fail the mint-time round trip and are
//   refused as permanent; which ones depended on whether ANY crate in the build graph turned the feature on. attest asks for the feature
//   itself. Attack b04 / b03_float_feature. 20,000 pseudo-random finite floats, all recorded and all read back as themselves.
use misuse::*;
#[derive(Question)] #[question(kind = "q.x.v1", output = f64)] struct X(u64);
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let f: Attestor<X, f64> = Attestor::service(crate_name!(), "f", "1")?;
    let (mut state, mut refused, mut misread) = (0x9E3779B97F4A7C15u64, 0, 0);
    for i in 0..20_000u64 {
        state ^= state << 13; state ^= state >> 7; state ^= state << 17;
        let v = f64::from_bits(state);
        if !v.is_finite() { continue; }
        match f.record(&X(i), Answer::Given(v)) {
            Err(_) => refused += 1,
            Ok(a) => {
                let back: Stored<f64> = serde_json::from_str(&serde_json::to_string(&a)?)?;
                match back.into_current(&f, &X(i)) { Ok(c) if c.given() == Some(&v) => {} _ => misread += 1 }
            }
        }
    }
    if refused == 0 && misread == 0 { runtime("0 refused, 0 misread") } else { silent("poison", &format!("{refused} refused, {misread} misread")) }
    Ok(())
}
