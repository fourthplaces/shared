use budget::ledger::IdemKey;
fn main() { let _ = IdemKey::of(&uuid::Uuid::new_v4().to_string()); }
