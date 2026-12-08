// EXPECT: COMPILER E0277
// ERR: Error
// MISUSE: a rejection means "re-ask", not "abort": `?` into `Box<dyn Error>` does not compile, so it cannot end a refresh loop at the first stale row.
use misuse::*;
fn refresh(row: Stored<u64>, who: &Reader<Word, u64>, q: &Word) -> Result<(), Box<dyn std::error::Error>> {
    let _current = row.into_current(who, q)?;
    Ok(())
}
fn main() {}
