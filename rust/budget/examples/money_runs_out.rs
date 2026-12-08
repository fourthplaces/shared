//! What `pay` returns when a ceiling is full: not a failure, finish the work and say which
//! ceiling. Kept compiled here so the README's claim about it cannot drift.
//!
//! `cargo run -p budget --example money_runs_out`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "examples assert by panicking; they are not product code"
)]

use budget::{Billed, CallCost, MeteredFailure, MeteredReply, PayError, Price, Spend, Usd};

async fn ask(spend: &Spend) -> Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>> {
    spend.pay(Price::lit("0.005"), || async { Ok(MeteredReply::new((), CallCost::unknown())) }).await
}

async fn finish_or_say_why(spend: &Spend) -> String {
    match ask(spend).await {
        Ok(_) => "done".into(),
        Err(PayError::OutOfMoney(e)) => format!("money ran out at the {}", e.limit.name()),
        Err(PayError::Stopped(s)) => format!("never went out (a bug: {})", s.is_bug()),
        Err(PayError::Call { paid_ref, .. }) => format!("failed, receipt {}", paid_ref.uuid()),
    }
}

#[tokio::main]
async fn main() {
    let spend = Spend::fake_cap(Usd::ZERO); // a cap of zero refuses every call, with the real code
    assert_eq!(finish_or_say_why(&spend).await, "money ran out at the allowance");
}
