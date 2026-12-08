use budget::ledger::AllowanceKey;
fn main() {
    let per_attempt = format!("search-{}", uuid::Uuid::new_v4());
    let _ = AllowanceKey::named(&per_attempt);
}
