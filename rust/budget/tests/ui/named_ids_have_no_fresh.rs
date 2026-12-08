use budget::ledger::*;
fn main() { let _ = Payer::fresh(); let _ = AmbientPayer::fresh(); let _ = WorkKey::fresh(); let _ = AllowanceKey::fresh(); let _ = AllowanceId::fresh(); let _ = MeterId::fresh(); }
