//! Read-only observations for consumer rehearsals against a disposable ledger.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{amount::usd_of_numeric, fault_of, PgLedger, Table};
use crate::{LedgerFault, ReservationId, Usd};

pub struct SettledPurchase {
    pub meter: Uuid,
    pub limit: Usd,
    pub settled_at: DateTime<Utc>,
}

/// Each settled receipt paid under a limited meter. Missing, open and uncapped receipts
/// have no such row, so a caller checking coverage must compare the result count.
pub async fn settled_purchases(ledger: &PgLedger, receipts: &[ReservationId]) -> Result<Vec<SettledPurchase>, LedgerFault> {
    let ids: Vec<_> = receipts.iter().map(|receipt| receipt.uuid()).collect();
    let rows: Vec<(Uuid, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT r.meter, m.max_micro_usd::text, r.settled_at FROM budget.reservation r
         JOIN budget.meter m ON m.meter = r.meter
         WHERE r.id = ANY($1) AND r.settled_at IS NOT NULL AND m.max_micro_usd IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(&ledger.core.pool)
    .await
    .map_err(|error| fault_of(error, Table::Reservation))?;
    rows.into_iter().map(|(meter, limit, settled_at)| {
        Ok(SettledPurchase { meter, limit: usd_of_numeric(&limit, Table::Meter)?, settled_at })
    }).collect()
}
