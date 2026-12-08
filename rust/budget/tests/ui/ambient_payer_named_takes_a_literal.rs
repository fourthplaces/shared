use budget::ledger::AmbientPayer;
fn main() {
    let per_boot = format!("signin-{}", uuid::Uuid::new_v4());
    let _ = AmbientPayer::named(&per_boot);
}
