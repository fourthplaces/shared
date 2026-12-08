//! Counters and sums come out of Postgres as `numeric` and are read here as `Usd`.
//!
//! A counter is a sum of many bills, so it can legitimately exceed what one `Usd` (an `i64` of
//! micro-dollars) holds. sqlx cannot decode a `numeric` without a decimal crate, and an `::bigint`
//! cast in SQL would raise 22003 on exactly the figure we want to name, so the statements cast to
//! `text` (an exact integer string) and this is the ONE place that turns it into a `Usd`.

use crate::errors::{corrupt, LedgerFault, Table};
use crate::usd::Usd;

/// `text` is the integer form of a non-negative `numeric`. Anything that is not such an integer is a
/// corrupt row; a well-formed figure above `i64::MAX` is a total no `Usd` can say.
pub(super) fn usd_of_numeric(text: &str, table: Table) -> Result<Usd, LedgerFault> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(corrupt(table));
    }
    // All digits, so a parse failure can only be magnitude.
    let out_of_range = LedgerFault::OutOfRange {
        table: table.name(),
    };
    let Ok(n) = text.parse::<u64>() else {
        return Err(out_of_range);
    };
    let Ok(n) = i64::try_from(n) else {
        return Err(out_of_range);
    };
    Usd::from_col(n).ok_or_else(|| corrupt(table))
}

/// A counter as an exact whole number, for a figure that is added to or subtracted from before it is read as a `Usd` (a wallet's
/// balance is top-ups minus bills, and either may be far above one `Usd`). `numeric(38,0)` is under 10^38, which an `i128` holds.
pub(super) fn count_of_numeric(text: &str, table: Table) -> Result<i128, LedgerFault> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(corrupt(table));
    }
    text.parse::<i128>().map_err(|_cause| corrupt(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Table = Table::Meter;

    #[test]
    fn an_integer_that_fits_is_a_usd() {
        assert_eq!(usd_of_numeric("0", T), Ok(Usd::ZERO));
        assert_eq!(
            usd_of_numeric("9223372036854775807", T).map(Usd::micro_usd),
            Ok(i64::MAX as u64)
        );
    }

    #[test]
    fn a_total_above_i64_max_is_out_of_range_not_corrupt() {
        for big in [
            "9223372036854775808",
            "18446744073709551616",
            "99999999999999999999999999999999999999",
        ] {
            assert_eq!(
                usd_of_numeric(big, T),
                Err(LedgerFault::OutOfRange { table: T.name() }),
                "{big}"
            );
        }
    }

    #[test]
    fn a_negative_or_malformed_figure_is_corrupt() {
        for bad in ["-1", "", "1.5", "1e3", " 7"] {
            assert!(
                matches!(usd_of_numeric(bad, T), Err(LedgerFault::Bug { .. })),
                "{bad:?}"
            );
        }
    }
}
