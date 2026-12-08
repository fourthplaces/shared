use budget::ledger::{Line, LineId, UnitId};
fn main() { let _ = Line { line_id: LineId::from_uuid(uuid::Uuid::new_v4()).unwrap(), unit_id: UnitId::from_uuid(uuid::Uuid::new_v4()).unwrap(), amount: budget::Usd::ZERO }; }
