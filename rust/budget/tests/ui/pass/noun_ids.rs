use budget::ledger::{AllowanceKey, IdemKey, Noun, Payer};

// An app names the nouns it already stores, once, on types of its own.
struct Workspace(uuid::Uuid);
struct Search(uuid::Uuid);
struct Payment(uuid::Uuid);
impl Noun for Workspace { fn noun_id(&self) -> uuid::Uuid { self.0 } }
impl Noun for Search { fn noun_id(&self) -> uuid::Uuid { self.0 } }
impl Noun for Payment { fn noun_id(&self) -> uuid::Uuid { self.0 } }

fn main() {
    let id = uuid::Uuid::nil();
    let _payer = Payer::of(&Workspace(id));
    let _unit = AllowanceKey::of(&Search(id));
    let _grant = IdemKey::of(&Payment(id));
    let _backfill = AllowanceKey::named("backfill");
}
