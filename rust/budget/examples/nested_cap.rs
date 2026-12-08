//! A sub-cap inside an attempt counts against itself and every level above it. Kept compiled
//! here so the README's claim about it cannot drift.
//!
//! `cargo run -p budget --example nested_cap`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "examples assert by panicking; they are not product code"
)]

use budget::{Billed, CallCost, MeteredFailure, MeteredReply, Limit, NestError, PayError, Price, Spend, Usd};

async fn ask(spend: &Spend) -> Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>> {
    spend.pay(Price::lit("0.005"), || async { Ok(MeteredReply::new((), CallCost::unknown())) }).await
}

#[tokio::main]
async fn main() {
    let spend = Spend::fake_cap(Usd::dollars(5));

    // Inside the closure use `grading`, never `spend`: a call through `spend` would not count
    // against the small cap. A hold of $0.005 does not fit under $0.001, though $5 has room.
    let graded = spend
        .with_cap(Usd::parse("0.001").unwrap(), async |grading| ask(&grading).await.map(|_| ()))
        .await
        .unwrap();
    assert!(matches!(graded.value, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Meter));

    // A sub-cap can never be bigger than its parent. Refused, never quietly trimmed.
    let refused = spend.with_cap(Usd::dollars(6), async |_sub| ()).await;
    assert!(matches!(refused, Err(NestError::ExceedsParent { .. })));
}
