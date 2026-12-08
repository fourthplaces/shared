//! sqlx errors, classified once. Nothing outside `budget::pg` names an sqlx type, and no fault is
//! decided by message text: only the typed error and the SQLSTATE.

use crate::errors::{corrupt, LedgerFault, ReadError, Sqlstate, Table};

/// Classifies a `LedgerFault` on a read path: missing budget schema or tables (`42P01`
/// `undefined_table`, `3F000` `invalid_schema_name`) become [`ReadError::SchemaMissing`] instead of
/// leaking raw SQLSTATE codes to callers.
pub(crate) fn read_fault_of(fault: LedgerFault) -> ReadError {
    // standard: PostgreSQL manual, Appendix A "PostgreSQL Error Codes", Table A.1 (SQLSTATE)
    match fault {
        LedgerFault::Bug {
            sqlstate: Sqlstate::Code(code),
            ..
        } if code == *b"42P01" || code == *b"3F000" => ReadError::SchemaMissing,
        other => ReadError::Ledger(other),
    }
}

/// Classifies a PostgreSQL error on a read path through [`fault_of`] and [`read_fault_of`].
pub(crate) fn read_fault(e: sqlx::Error, table: Table) -> ReadError {
    read_fault_of(fault_of(e, table))
}

fn sqlstate(code: &str) -> Sqlstate {
    let b = code.as_bytes();
    match <[u8; 5]>::try_from(b) {
        Ok(arr) => Sqlstate::Code(arr),
        Err(_) => Sqlstate::NotReported,
    }
}

/// The fault of one statement. `table` names what it was reading or writing: it rides on the
/// fault as data (`OutOfRange`, `Bug`), never as a variant. A pool wait that timed out is
/// `Unavailable`; how long it waited is on the `budget.pool_acquire` span, where the wait is measured.
pub(crate) fn fault_of(e: sqlx::Error, table: Table) -> LedgerFault {
    let bug = |sqlstate| LedgerFault::Bug {
        sqlstate,
        table: Some(table.name()),
    };
    match e {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::WorkerCrashed => LedgerFault::Unavailable,
        sqlx::Error::Database(d) => {
            let code = d.code().map(|c| c.into_owned());
            let Some(code) = code else {
                return bug(Sqlstate::NotReported);
            };
            let state = sqlstate(&code);
            match code.as_str() { // standard: PostgreSQL manual, Appendix A "PostgreSQL Error Codes", Table A.1 (SQLSTATE)
                // Lock timeout, statement timeout, serialization failure.
                "55P03" | "57014" | "40001" => LedgerFault::Busy { sqlstate: state },
                "42501" | "25006" => LedgerFault::NotPermitted,
                "57P01" | "57P02" | "57P03" => LedgerFault::Unavailable,
                "22003" => LedgerFault::OutOfRange {
                    table: table.name(),
                },
                c if c.starts_with("08") => LedgerFault::Unavailable,
                // A deadlock (40P01), a violated constraint (23xxx), anything unclassified.
                _ => bug(state),
            }
        }
        sqlx::Error::RowNotFound
        | sqlx::Error::ColumnDecode { .. }
        | sqlx::Error::Decode(_)
        | sqlx::Error::ColumnNotFound(_)
        | sqlx::Error::ColumnIndexOutOfBounds { .. }
        | sqlx::Error::TypeNotFound { .. } => corrupt(table),
        _ => bug(Sqlstate::NotReported),
    }
}
