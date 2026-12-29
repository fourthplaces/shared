//! PG16 query-plan regression test for meter-family reads (`reads.rs::buckets_on`,
//! `spend_each_in`, `audit_in`, and `engine.rs::reservation_ids_on`):
//!
//! With real parent-child rows in `budget.meter`, `WHERE meter IN (WITH RECURSIVE fam ...)` causes
//! PostgreSQL's generic planner to estimate `fam` at ~300+ rows and fall back to a full sequential
//! scan of `budget.reservation` on every `Work::close` / `spend` / `audit` call. Materializing the
//! recursive family into `ids AS MATERIALIZED (SELECT array_agg(DISTINCT meter) AS arr FROM fam)`
//! and probing `r.meter IS NOT NULL AND r.meter = ANY(ids.arr)` guarantees `reservation_meter_idx`
//! index usage in a single SQL statement.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use budget::contract::PgScratch;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

#[tokio::test]
#[ignore = "needs TEST_DATABASE_URL (local PG16)"]
async fn meter_family_queries_use_reservation_meter_idx_under_generic_plan_with_nested_meters() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let scratch = PgScratch::create(&url).await;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&scratch.url())
        .await
        .unwrap();
    budget::pg::migrate(&pool).await.unwrap();

    // Seed 1 payer, 1 allowance, 2,000 root meters + 6,000 child meters + 40,000 reservations so
    // `budget.meter.parent` has realistic fan-out and `budget.reservation` is large enough that a
    // bad recursive estimate flips `IN (WITH RECURSIVE ...)` to a full-table Seq Scan.
    let payer = Uuid::new_v4();
    let allowance = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO budget.payer (payer, day_cap_kind, day_cap_micro_usd, use_kind, set_at)
         VALUES ($1, 'unmetered', NULL, 'metered', now())",
    )
    .bind(payer)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO budget.allowance (allowance, payer, opened_at)
         VALUES ($1, $2, now())",
    )
    .bind(allowance)
    .bind(payer)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO budget.meter (meter, allowance, parent, max_micro_usd, depth, work_key, state, opened_at)
         SELECT gen_random_uuid(), $1, NULL, NULL, 0, gen_random_uuid(), 'open', now()
           FROM generate_series(1, 2000)",
    )
    .bind(allowance)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH roots AS (
             SELECT meter, row_number() OVER () - 1 AS rn
               FROM budget.meter
              WHERE parent IS NULL
         )
         INSERT INTO budget.meter (meter, allowance, parent, max_micro_usd, depth, work_key, state, opened_at)
         SELECT gen_random_uuid(), $1, r.meter, 100000, 1, NULL, 'open', now()
           FROM generate_series(0, 5999) g
           JOIN roots r ON r.rn = (g % 2000)",
    )
    .bind(allowance)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH all_meters AS (
             SELECT meter, row_number() OVER () - 1 AS rn
               FROM budget.meter
         )
         INSERT INTO budget.reservation
             (id, payer, allowance, meter, day, held_micro_usd, hold_kind, attempt, charge,
              charged_micro_usd, ended, listed, created_at, settled_at)
         SELECT gen_random_uuid(), $1, $2, m.meter, DATE '2026-12-29', 1000, 'flat',
                gen_random_uuid(), 'stated', 500, 'ok', false, now(), now()
           FROM generate_series(0, 39999) g
           JOIN all_meters m ON m.rn = (g % 8000)",
    )
    .bind(payer)
    .bind(allowance)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE budget.meter").execute(&pool).await.unwrap();
    sqlx::query("ANALYZE budget.reservation")
        .execute(&pool)
        .await
        .unwrap();

    let probe_meter: Uuid = sqlx::query_scalar("SELECT meter FROM budget.meter LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();

    let queries: [(&str, &str); 4] = [
        (
            "buckets_on",
            "WITH RECURSIVE fam AS (
                 SELECT meter FROM budget.meter WHERE meter = $1
                 UNION ALL SELECT m.meter FROM budget.meter m JOIN fam f ON m.parent = f.meter
             ),
             ids AS MATERIALIZED (
                 SELECT array_agg(DISTINCT meter) AS arr FROM fam
             )
             SELECT count(*)::bigint
               FROM budget.reservation_charge r, ids
              WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)",
        ),
        (
            "spend_each_in",
            "WITH RECURSIVE fam AS (
                 SELECT meter AS root, meter FROM budget.meter WHERE meter = ANY($1::uuid[])
                 UNION ALL SELECT f.root, m.meter FROM budget.meter m JOIN fam f ON m.parent = f.meter
             ),
             ids AS MATERIALIZED (
                 SELECT array_agg(DISTINCT meter) AS arr FROM fam
             ),
             res AS (
                 SELECT r.meter, r.counted_micro_usd, r.unconfirmed_micro_usd, r.charge_kind
                   FROM budget.reservation_charge r, ids
                  WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)
             )
             SELECT f.root, count(r.meter)::bigint
               FROM fam f
               LEFT JOIN res r ON r.meter = f.meter
              GROUP BY f.root",
        ),
        (
            "audit_in",
            "WITH RECURSIVE fam AS (
                 SELECT meter FROM budget.meter WHERE meter = $1
                 UNION ALL SELECT m.meter FROM budget.meter m JOIN fam f ON m.parent = f.meter
             ),
             ids AS MATERIALIZED (
                 SELECT array_agg(DISTINCT meter) AS arr FROM fam
             )
             SELECT count(*)::bigint
               FROM budget.reservation r, ids
              WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)",
        ),
        (
            "reservation_ids_on",
            "WITH RECURSIVE fam AS (
                 SELECT meter FROM budget.meter WHERE meter = $1
                 UNION ALL SELECT m.meter FROM budget.meter m JOIN fam f ON m.parent = f.meter
             ),
             ids AS MATERIALIZED (
                 SELECT array_agg(DISTINCT meter) AS arr FROM fam
             ),
             res AS (
                 SELECT r.id
                   FROM budget.reservation r, ids
                  WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)
             )
             SELECT res.id
               FROM (SELECT 1 FROM ids WHERE ids.arr IS NOT NULL) present
               LEFT JOIN res ON true",
        ),
    ];

    for (name, sql) in queries {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
            .execute(&mut *tx)
            .await
            .unwrap();
        let param_ty = if name == "spend_each_in" { "uuid[]" } else { "uuid" };
        let prep = format!("PREPARE plan_check_{name}({param_ty}) AS {sql}");
        sqlx::query(&prep).execute(&mut *tx).await.unwrap();
        let explain_sql = if name == "spend_each_in" {
            format!("EXPLAIN (FORMAT TEXT) EXECUTE plan_check_{name}(ARRAY['{probe_meter}'::uuid])")
        } else {
            format!("EXPLAIN (FORMAT TEXT) EXECUTE plan_check_{name}('{probe_meter}'::uuid)")
        };
        let plan_lines: Vec<String> = sqlx::query_scalar(&explain_sql)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();

        let plan_text = plan_lines.join("\n");
        assert!(
            plan_text.contains("reservation_meter_idx"),
            "{name} MUST use reservation_meter_idx under generic plan:\n{plan_text}"
        );
        assert!(
            !plan_text.contains("Seq Scan on reservation"),
            "{name} MUST NOT Seq Scan budget.reservation under generic plan:\n{plan_text}"
        );
    }
}
