// EXPECT: COMPILER E0271
// ERR: type mismatch resolving
// MISUSE: Cents(500) and Dollars(500) are one serialized value, and the answer type is not in the attestor id. The question names its answer type
//   (`output = Cents`), so an attestor of `Dollars` for it does not compile: the same-build case is closed. NOT closed, and not coded: the same question
//   across builds (a deploy changes `Output` from Cents to Dollars and keeps the attestor's name and version, so 500 cents reads as 500 dollars).
//   An answer's meaning is part of the version you bump (README, "What this does not stop"). Attack m09 / a01.
use misuse::*;
use serde::{Deserialize, Serialize};
#[derive(Question)] #[question(kind = "q.price.v1", output = Cents)] struct Item(String);
#[derive(Serialize, Deserialize, PartialEq, Debug)] #[serde(transparent)] struct Cents(u64);
#[derive(Serialize, Deserialize, PartialEq, Debug)] #[serde(transparent)] struct Dollars(u64);
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _c: Attestor<Item, Cents> = Attestor::service(crate_name!(), "price", "1")?;
    let _d: Attestor<Item, Dollars> = Attestor::service(crate_name!(), "price", "1")?;
    Ok(())
}
