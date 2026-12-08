//! Opening and sealing, the Postgres half: the allowance and its opening grant (one statement), a
//! root cap (one insert), a nested cap (one insert under `FOR SHARE` of its parent) and the seal
//! (one transaction over the family). Named work runs the same statements inside a transaction that
//! checks the worker's authority first. No business work or outside call runs inside any of them, so
//! no pool connection waits on one and the lock order is the function body. The one piece of app code
//! inside a transaction is that check, which runs before any money lock is taken.

use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::authority::{Authority, Kind};
use crate::cap::MAX_NEST_DEPTH;
use crate::engine::SealedRead;
use crate::errors::{
    corrupt, AllowanceError, AuthorityFailed, CapError, LedgerFault, NestError, Table, WorkError,
};
use crate::ids::{AllowanceId, AllowanceKey, MeterId, Payer, SealReason, WorkKey};
use crate::reads::Counted;
use crate::usd::Usd;

use super::codes::{OpenedBy, StateCol, UseKind};
use super::fault::fault_of;
use super::reads::buckets_on;
use super::{since_ms, PgCore};

fn seal_reason(col: Option<&str>) -> Result<SealReason, LedgerFault> {
    col.and_then(SealReason::from_col)
        .ok_or_else(|| corrupt(Table::Meter))
}

/// The first thing a named-work transaction does, so ownership is decided before any money lock and holds to the commit.
pub(super) async fn authority_holds(
    authority: &Authority,
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), AuthorityFailed> {
    match &authority.0 {
        Kind::Postgres(check) => check.check_in(tx).await,
        #[cfg(feature = "fakes")]
        Kind::Fake(_) => Err(crate::authority::foreign()),
    }
}

/// Locks `root`, then every meter below it level by level, all `FOR NO KEY UPDATE`, and returns the
/// family (root first). Locking a parent BEFORE reading its children is what makes the family
/// complete: a nested open takes `FOR SHARE` of its parent, which waits behind our lock, so no
/// child can appear under a meter we hold. Meters are only ever locked root to leaf, the order
/// `reserve` takes them in. `None` when `root` does not exist.
pub(super) async fn lock_family(
    conn: &mut PgConnection,
    root: MeterId,
) -> Result<Option<Vec<Uuid>>, LedgerFault> {
    let locked: Option<(Uuid,)> =
        sqlx::query_as("SELECT meter FROM budget.meter WHERE meter = $1 FOR NO KEY UPDATE")
            .bind(root)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| fault_of(e, Table::Meter))?;
    let Some((root,)) = locked else {
        return Ok(None);
    };
    let mut family = vec![root];
    let mut level = vec![root];
    // Depth is at most MAX_NEST_DEPTH, so that many levels of children exist; the loop ends on the
    // first level with none.
    while !level.is_empty() {
        let children: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT meter FROM budget.meter WHERE parent = ANY($1) ORDER BY meter FOR NO KEY UPDATE",
        )
        .bind(&level)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| fault_of(e, Table::Meter))?;
        level = children.into_iter().map(|c| c.0).collect();
        family.extend(level.iter().copied());
    }
    Ok(Some(family))
}

/// Seals every still-open meter of `family` with `reason`; a sealed one keeps its FIRST reason.
pub(super) async fn seal_rows(
    conn: &mut PgConnection,
    family: &[Uuid],
    reason: SealReason,
    now: DateTime<Utc>,
) -> Result<u64, LedgerFault> {
    let done = sqlx::query(
        "UPDATE budget.meter SET state = 'sealed', sealed_reason = $3, sealed_at = $2
          WHERE meter = ANY($1) AND state = 'open'",
    )
    .bind(family)
    .bind(now)
    .bind(reason.as_col())
    .execute(&mut *conn)
    .await
    .map_err(|e| fault_of(e, Table::Meter))?;
    Ok(done.rows_affected())
}

/// `open_cap`, on the caller's connection: ONE insert whose conflict answers `KeyInUse` for an open
/// key and `Sealed` for an ended one. Locks nothing beyond the insert's own row.
pub(super) async fn open_cap_in(
    conn: &mut PgConnection,
    allowance: AllowanceId,
    key: &WorkKey,
    now: DateTime<Utc>,
) -> Result<MeterId, CapError> {
    let meter = key.meter();
    let g = |e: sqlx::Error| CapError::Ledger(fault_of(e, Table::Meter));
    let inserted: Option<(Uuid,)> = sqlx::query_as(
        "INSERT INTO budget.meter (meter, allowance, state, depth, work_key, opened_at)
         VALUES ($1, $2, 'open', 0, $3, $4)
         ON CONFLICT DO NOTHING RETURNING meter",
    )
    .bind(meter)
    .bind(allowance)
    .bind(key.uuid())
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(g)?;
    if inserted.is_some() {
        return Ok(meter);
    }
    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT state, sealed_reason FROM budget.meter WHERE meter = $1")
            .bind(meter)
            .fetch_optional(&mut *conn)
            .await
            .map_err(g)?;
    match existing.map(|(state, reason)| (StateCol::from_col(&state), reason)) {
        Some((Some(StateCol::Open), _)) => Err(CapError::KeyInUse),
        Some((Some(StateCol::Sealed), reason)) => Err(CapError::Sealed {
            reason: seal_reason(reason.as_deref()).map_err(CapError::Ledger)?,
        }),
        _ => Err(CapError::Ledger(corrupt(Table::Meter))),
    }
}

/// A child row, or nothing when the parent refused it or a racer made it first. The statement checks the parent's
/// state, depth and limit in its own WHERE under `FOR SHARE` (not KEY SHARE: a seal updates `state`, a non-key update,
/// which does not conflict with KEY SHARE, so a child could be inserted under a parent whose seal is in flight and
/// escape it).
async fn insert_child(
    conn: &mut PgConnection,
    child: MeterId,
    parent: MeterId,
    cap: Usd,
    opened_by: OpenedBy,
    now: DateTime<Utc>,
) -> Result<bool, NestError> {
    let inserted: Option<(Uuid,)> = sqlx::query_as(
        "INSERT INTO budget.meter (meter, allowance, parent, depth, max_micro_usd, state, opened_at, opened_by)
         SELECT $1, p.allowance, p.meter, p.depth + 1, $2, 'open', $3, $6
           FROM budget.meter p
          WHERE p.meter = $4 AND p.state = 'open' AND p.depth < $5
            AND $2 <= COALESCE(p.max_micro_usd, (SELECT max_micro_usd FROM budget.allowance_cap WHERE allowance = p.allowance))
            FOR SHARE OF p
         ON CONFLICT DO NOTHING
         RETURNING meter",
    )
    .bind(child)
    .bind(cap.col())
    .bind(now)
    .bind(parent)
    .bind(i16::from(MAX_NEST_DEPTH))
    .bind(opened_by.as_col())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| NestError::Ledger(fault_of(e, Table::Meter)))?;
    Ok(inserted.is_some())
}

/// `(state, sealed_reason, depth, limit)` of a parent.
type ParentRow = (String, Option<String>, i16, Option<i64>);

/// Why `insert_child` made no row, in the statement's own order of refusal.
async fn child_refusal(conn: &mut PgConnection, parent: MeterId, cap: Usd) -> NestError {
    let row: Result<Option<ParentRow>, sqlx::Error> = sqlx::query_as(
        "SELECT p.state, p.sealed_reason, p.depth,
                LEAST(COALESCE(p.max_micro_usd::numeric, c.max_micro_usd), 9223372036854775807::numeric)::bigint
           FROM budget.meter p
           LEFT JOIN budget.allowance_cap c ON c.allowance = p.allowance
          WHERE p.meter = $1",
    )
    .bind(parent)
    .fetch_optional(&mut *conn)
    .await;
    let (state, reason, depth, limit) = match row {
        Ok(Some(found)) => found,
        Ok(None) => return NestError::Ledger(corrupt(Table::Meter)),
        Err(e) => return NestError::Ledger(fault_of(e, Table::Meter)),
    };
    if StateCol::from_col(&state) == Some(StateCol::Sealed) {
        return match seal_reason(reason.as_deref()) {
            Ok(reason) => NestError::Sealed { reason },
            Err(fault) => NestError::Ledger(fault),
        };
    }
    if depth >= i16::from(MAX_NEST_DEPTH) {
        return NestError::TooDeep;
    }
    match limit.and_then(Usd::from_col) {
        Some(parent) => NestError::ExceedsParent { parent, asked: cap },
        None => NestError::Ledger(corrupt(Table::Meter)),
    }
}

async fn open_child(
    conn: &mut PgConnection,
    child: MeterId,
    parent: MeterId,
    cap: Usd,
    now: DateTime<Utc>,
) -> Result<MeterId, NestError> {
    if insert_child(conn, child, parent, cap, OpenedBy::Callback, now).await? {
        return Ok(child);
    }
    Err(child_refusal(conn, parent, cap).await)
}

/// What a row's `opened_by` says. A word this build does not know is a corrupt row, never a guess at either lifetime.
pub(super) fn opened_by_of(col: &str) -> Result<OpenedBy, LedgerFault> {
    OpenedBy::from_col(col).ok_or_else(|| corrupt(Table::Meter))
}

/// A named child that is already there, compared with what is asked now. `None`: there is no such row.
async fn named_child(
    conn: &mut PgConnection,
    child: MeterId,
    parent: MeterId,
    asked: Usd,
) -> Result<Option<MeterId>, WorkError> {
    let found: Option<(Option<Uuid>, Option<i64>, String)> =
        sqlx::query_as("SELECT parent, max_micro_usd, opened_by FROM budget.meter WHERE meter = $1")
            .bind(child)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| WorkError::Ledger(fault_of(e, Table::Meter)))?;
    let Some((stored_parent, limit, opened_by)) = found else {
        return Ok(None);
    };
    match opened_by_of(&opened_by)? {
        OpenedBy::Named => {}
        OpenedBy::Callback => return Err(WorkError::HeldByCallback),
    }
    if stored_parent != Some(parent.uuid()) {
        return Err(WorkError::OtherOwner);
    }
    let existing = limit
        .and_then(Usd::from_col)
        .ok_or_else(|| WorkError::Ledger(corrupt(Table::Meter)))?;
    if existing != asked {
        return Err(WorkError::NumbersChanged { existing, asked });
    }
    Ok(Some(child))
}

/// Locks the family, seals what is open with `Finished`, and reads its `Sum` under those locks.
async fn seal_family(conn: &mut PgConnection, meter: MeterId, now: DateTime<Utc>) -> Result<SealedRead, LedgerFault> {
    let family = lock_family(&mut *conn, meter)
        .await?
        .ok_or_else(|| corrupt(Table::Meter))?;
    seal_rows(&mut *conn, &family, SealReason::Finished, now).await?;
    // A family total above `i64::MAX` is a fact about the money, not a fault of the seal: the
    // seal commits and says the figure is unsayable. Any other read fault drops the transaction
    // (rolled back), and a retry runs the whole seal again.
    match buckets_on(&mut *conn, Counted::Meter(meter)).await {
        Ok(b) => Ok(SealedRead::Sum(b.sum())),
        Err(f @ LedgerFault::OutOfRange { .. }) => Ok(SealedRead::Unsayable(f)),
        Err(f) => Err(f),
    }
}

impl PgCore {
    /// Shared body for `open_allowance_in` / `open_allocation_in`. `soft` is the only difference:
    /// it becomes `is_soft` in the INSERT and governs the mode-conflict check on replay.
    async fn open_in(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
        soft: bool,
    ) -> Result<AllowanceId, AllowanceError> {
        let id = key.allowance();
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let g = |e: sqlx::Error| AllowanceError::Ledger(fault_of(e, Table::Allowance));
        let kind: Option<(String,)> =
            sqlx::query_as("SELECT use_kind FROM budget.payer WHERE payer = $1")
                .bind(payer)
                .fetch_optional(&mut *conn)
                .await
                .map_err(g)?;
        if kind.as_ref().and_then(|k| UseKind::from_col(&k.0)) != Some(UseKind::Metered) {
            return Err(AllowanceError::UnknownPayer(payer));
        }
        let t1 = self.clock.now();
        let now = self.clock.now();
        let inserted: Option<(Uuid,)> = sqlx::query_as(
            "WITH ins AS (
                 INSERT INTO budget.allowance (allowance, payer, is_soft, opened_at) VALUES ($1, $2, $5, $3)
                 ON CONFLICT DO NOTHING RETURNING allowance)
             INSERT INTO budget.grant (allowance, seq, add_micro_usd, granted_at)
             SELECT allowance, 1, $4, $3 FROM ins RETURNING allowance",
        )
        .bind(id)
        .bind(payer)
        .bind(now)
        .bind(amount.col())
        .bind(soft)
        .fetch_optional(&mut *conn)
        .await
        .map_err(g)?;
        if inserted.is_some() {
            tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
            return Ok(id);
        }
        let (owner, opening, is_soft): (Uuid, i64, bool) = sqlx::query_as(
            "SELECT a.payer, g.add_micro_usd, a.is_soft FROM budget.allowance a
               JOIN budget.grant g ON g.allowance = a.allowance AND g.seq = 1
              WHERE a.allowance = $1",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .map_err(g)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        if owner != payer.uuid() {
            let existing = Payer::from_column(owner)
                .map_err(|_bad| AllowanceError::Ledger(corrupt(Table::Allowance)))?;
            return Err(AllowanceError::OwnerMismatch { existing });
        }
        if is_soft != soft {
            return Err(AllowanceError::ModeConflict { existing_soft: is_soft });
        }
        let existing =
            Usd::from_col(opening).ok_or(AllowanceError::Ledger(corrupt(Table::Grant)))?;
        if existing != amount {
            return Err(AllowanceError::NumbersChanged {
                existing,
                asked: amount,
            });
        }
        Ok(id)
    }

    pub(super) async fn open_allowance_in(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        self.open_in(payer, key, cap, false).await
    }

    pub(super) async fn open_allocation_in(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        self.open_in(payer, key, amount, true).await
    }

    pub(super) async fn open_cap_pooled(
        &self,
        allowance: AllowanceId,
        key: &WorkKey,
    ) -> Result<MeterId, CapError> {
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let t1 = self.clock.now();
        let r = open_cap_in(&mut conn, allowance, key, self.clock.now()).await;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        r
    }

    /// A nested cap: ONE insert (`insert_child`). Under named work, that insert inside the checked transaction.
    pub(super) async fn open_nested_in(
        &self,
        parent: MeterId,
        cap: Usd,
        authority: Option<&Authority>,
    ) -> Result<MeterId, NestError> {
        let child = MeterId::mint();
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let t1 = self.clock.now();
        let r = match authority {
            None => open_child(&mut conn, child, parent, cap, self.clock.now()).await,
            Some(authority) => {
                let g = |e: sqlx::Error| NestError::Ledger(fault_of(e, Table::Meter));
                let mut tx = conn.begin().await.map_err(g)?;
                authority_holds(authority, &mut tx).await.map_err(NestError::Authority)?;
                open_child(&mut tx, child, parent, cap, self.clock.now()).await?;
                tx.commit().await.map_err(g)?;
                Ok(child)
            }
        };
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        r
    }

    /// The root of named work, in one checked transaction: the insert, or a read of the row that is already there.
    pub(super) async fn open_work_in(
        &self,
        allowance: AllowanceId,
        key: &WorkKey,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        let meter = key.meter();
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let t1 = self.clock.now();
        let g = |e: sqlx::Error| WorkError::Ledger(fault_of(e, Table::Meter));
        let mut tx = conn.begin().await.map_err(g)?;
        authority_holds(authority, &mut tx).await.map_err(WorkError::Authority)?;
        let inserted: Option<(Uuid,)> = sqlx::query_as(
            "INSERT INTO budget.meter (meter, allowance, state, depth, work_key, opened_at, opened_by)
             VALUES ($1, $2, 'open', 0, $3, $4, $5)
             ON CONFLICT DO NOTHING RETURNING meter",
        )
        .bind(meter)
        .bind(allowance)
        .bind(key.uuid())
        .bind(self.clock.now())
        .bind(OpenedBy::Named.as_col())
        .fetch_optional(&mut *tx)
        .await
        .map_err(g)?;
        if inserted.is_none() {
            let (owner, opened_by): (Uuid, String) =
                sqlx::query_as("SELECT allowance, opened_by FROM budget.meter WHERE meter = $1")
                    .bind(meter)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(g)?;
            match opened_by_of(&opened_by)? {
                OpenedBy::Named => {}
                OpenedBy::Callback => return Err(WorkError::HeldByCallback),
            }
            if owner != allowance.uuid() {
                return Err(WorkError::OtherOwner);
            }
        }
        tx.commit().await.map_err(g)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        Ok(meter)
    }

    /// A named child, in one checked transaction. The row is looked for twice, because a racer's insert can commit
    /// between the first look and this one's `ON CONFLICT`.
    pub(super) async fn open_named_cap_in(
        &self,
        parent: MeterId,
        key: &WorkKey,
        limit: Usd,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        let child = MeterId::of_child(parent, key);
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let t1 = self.clock.now();
        let g = |e: sqlx::Error| WorkError::Ledger(fault_of(e, Table::Meter));
        let mut tx = conn.begin().await.map_err(g)?;
        authority_holds(authority, &mut tx).await.map_err(WorkError::Authority)?;
        let mut found = named_child(&mut tx, child, parent, limit).await?;
        if found.is_none() {
            let now = self.clock.now();
            let made = insert_child(&mut tx, child, parent, limit, OpenedBy::Named, now)
                .await
                .map_err(WorkError::of_child)?;
            found = if made {
                Some(child)
            } else {
                named_child(&mut tx, child, parent, limit).await?
            };
        }
        let Some(child) = found else {
            return Err(WorkError::of_child(child_refusal(&mut tx, parent, limit).await));
        };
        tx.commit().await.map_err(g)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        Ok(child)
    }

    /// The close of named work: the seal, inside a transaction that checks the worker first.
    pub(super) async fn close_work_in(
        &self,
        meter: MeterId,
        authority: &Authority,
    ) -> Result<SealedRead, WorkError> {
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        let g = |e: sqlx::Error| WorkError::Ledger(fault_of(e, Table::Meter));
        let mut tx = conn.begin().await.map_err(g)?;
        authority_holds(authority, &mut tx).await.map_err(WorkError::Authority)?;
        let read = seal_family(&mut tx, meter, self.clock.now()).await?;
        tx.commit().await.map_err(g)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t0));
        Ok(read)
    }

    /// The seal: ONE transaction on ONE connection. Lock the family root to leaf, seal what is
    /// open (a sweep's earlier reason stays), read the family `Sum` WITH THE LOCKS HELD, COMMIT.
    /// No reserve can be admitted and no stated settle can land while the locks are held, so the
    /// `Sum` is the family's figure at the instant of the seal.
    pub(super) async fn seal_in(&self, meter: MeterId) -> Result<SealedRead, LedgerFault> {
        let t0 = self.clock.now();
        let mut conn = self.acquire().await?;
        let mut tx = conn.begin().await.map_err(|e| fault_of(e, Table::Meter))?;
        let read = seal_family(&mut tx, meter, self.clock.now()).await?;
        tx.commit().await.map_err(|e| fault_of(e, Table::Meter))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t0));
        Ok(read)
    }
}
