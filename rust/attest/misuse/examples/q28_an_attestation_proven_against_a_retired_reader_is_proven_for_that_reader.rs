// EXPECT: SILENT design
// MISUSE: the README says "you only hold an Attestation after you asked or after into_current passed". It passes against whichever Reader you hand it,
//   including a retired constructor's. ACCEPTED (documented): pass today's reader. The downstream row records the digest of what it rested on, so
//   a check built from today's upstream finds the difference as BasisChanged. Attack brk4 (k).
use misuse::*;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (old, today) = (len("1"), len("2"));
    let w = Word::new("abc");
    let row = store(&old.ask(&w)?);
    match row.into_current(&old, &w) {
        Ok(att) => silent("design", &format!("proven against a retired reader: attestor {} is not today's {}", att.attestor(), today.id())),
        Err(_) => runtime("refused"),
    }
    Ok(())
}
